//! Resolves Python names through captured declarations, imports, and receivers.

mod aliases;
mod annotations;
mod classes;
mod elements;
mod generics;
mod initializers;
mod integers;
pub(super) mod lookups;
mod names;
mod operations;
mod overloads;
mod rebinding;
mod receiver_guards;
mod references;
mod slots;
mod stages;
mod star_imports;

pub(super) use classes::ClassOrders;
pub(super) use stages::{PythonPasses, PythonStage, PythonStep};

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_protocol::read::SymbolKind;
use rift_syntax::{
    ByteRange, PythonBuiltin, PythonClassCheck, PythonExtension, PythonKeyword, PythonName,
    ShippedLanguage, StaticBinding, StaticBindingKind, StaticCall, StaticCallee, SyntaxSymbol,
};

pub(super) use self::star_imports::Read;
use self::star_imports::StarName;
use super::replay::python::{FileRows, Link, ModuleFile};
use super::{Binding, File, Index, StaticOccurrence, Target, Work};
use crate::analyzer::module::python::{importable_namespace, python_import_target};

/// An established import terminal beside its written from-module token.
pub(super) struct PythonImportQualifier<'source> {
    pub(super) module: ByteRange,
    terminal: Target<'source>,
    from: rift_protocol::identity::SymbolAddress,
}

impl<'source> PythonImportQualifier<'source> {
    pub(super) fn from_import(
        binding: &StaticBinding,
        terminal: Target<'source>,
        occurrence: &StaticOccurrence,
    ) -> Option<Self> {
        let StaticBindingKind::PythonImport {
            module,
            export: Some(_),
        } = binding.kind
        else {
            return None;
        };
        Some(Self {
            module,
            terminal,
            from: occurrence.edge_from.as_ref()?.clone(),
        })
    }
}

/// What a file states for the Python tables without reading another file.
pub(super) fn file_rows(file: &File<'_>) -> FileRows {
    let mut writes = Vec::new();
    let mut instance_writes = BTreeMap::<&str, BTreeSet<&str>>::new();
    let mut work = Work::new();
    for binding in file.facts.bindings() {
        if let StaticBindingKind::PythonMemberWrite { receiver } = binding.kind
            && let Some(name) = file.text(binding.name)
        {
            match written_instance(file, receiver, &mut work) {
                Some(class) => {
                    instance_writes.entry(class).or_default().insert(name);
                }
                None => writes.push((Box::from(name), receiver)),
            }
        }
    }
    // The order is stable, so the writes to one member stay as the file has them.
    writes.sort_by(|(left, _), (right, _): &(Box<str>, _)| left.cmp(right));
    let mut classes = BTreeMap::<&str, BTreeSet<&str>>::new();
    for symbol in file.document.facts.symbols() {
        if let Some(class) = symbol.container.as_deref() {
            classes.entry(class).or_default().insert(&symbol.name);
        }
    }
    // Imports, loop targets and with targets can hide a method without a symbol.
    let scopes = file
        .document
        .facts
        .symbols()
        .iter()
        .filter(|symbol| symbol.kinds.contains(&SymbolKind::Constructible))
        .map(|symbol| (symbol.item_range, symbol.qualified_name.as_str()))
        .collect::<BTreeMap<_, _>>();
    for binding in file.facts.bindings() {
        if let Some(&class) = scopes.get(&binding.scope)
            && !matches!(binding.kind, StaticBindingKind::PythonMemberWrite { .. })
            && let Some(name) = file.text(binding.name)
        {
            classes.entry(class).or_default().insert(name);
        }
    }
    for scope in file.unsupported() {
        if let Some(&class) = scopes.get(scope) {
            classes.entry(class).or_default().insert("*");
        }
    }
    FileRows {
        module: module_file(file),
        writes,
        instance_writes: class_rows(instance_writes),
        members: class_rows(classes),
    }
}

/// Each class with each of its names, in order.
fn class_rows(classes: BTreeMap<&str, BTreeSet<&str>>) -> Vec<(Arc<str>, Box<str>)> {
    classes
        .into_iter()
        .flat_map(|(class, names)| {
            let class = Arc::<str>::from(class);
            names
                .into_iter()
                .map(move |name| (Arc::clone(&class), Box::from(name)))
        })
        .collect()
}

/// The class whose instance the written `receiver` holds, where the file alone tells: the
/// receiver of a method that is not static, with no other binding, `global` or `nonlocal` of
/// the name in that method and no deletion before the write. Any other receiver has to be
/// looked up.
fn written_instance<'source>(
    file: &File<'source>,
    receiver: ByteRange,
    work: &mut Work,
) -> Option<&'source str> {
    let name = file.text(receiver)?;
    let position = receiver.start;
    if file.blocked(position) {
        return None;
    }
    let around = ByteRange {
        start: position,
        end: position.checked_add(1)?,
    };
    let bindings = file.bindings_around(name, around).collect::<Vec<_>>();
    let ScopeLookup::Found(selected) = file.python_scope(&bindings, position, work) else {
        return None;
    };
    let scope = selected.scope;
    let mut bound = bindings
        .iter()
        .filter(|binding| Scope::of(file, binding) == scope);
    let (Some(binding), None) = (bound.next(), bound.next()) else {
        return None;
    };
    let StaticBindingKind::PythonReceiver { class_name } = binding.kind else {
        return None;
    };
    if scope.module
        || selected.redirected.is_some()
        || selected.rebound
        || binding.available_from > position
        || file
            .python_deletion_before(name, scope, position, work)
            .is_some()
    {
        return None;
    }
    let method = file.enclosing_callable(binding.name)?;
    if method.symbol.kinds.contains(&SymbolKind::Static) {
        return None;
    }
    let class = file.target_at(class_name)?;
    Some(class.symbol.qualified_name.as_str())
}

/// The module a file is, when its path is one Python imports.
fn module_file(file: &File<'_>) -> Option<ModuleFile> {
    if file.document.placement.unit().key().as_str() != file.document.path.as_str() {
        return None;
    }
    let identity = file.document.placement.logical_identity(".")?;
    let logical_path = identity.path();
    let module = importable_namespace(&logical_path)?;
    let (stem, extension) = PythonExtension::split(file.document.path.as_str())?;
    let (directory, package) = match stem.rsplit_once('/') {
        Some((directory, name)) if PythonName::DunderInit.matches(name) => (directory, true),
        None if PythonName::DunderInit.matches(stem) => ("", true),
        _ => (stem, false),
    };
    let relative = module.join("/");
    // A file whose directory does not end in its module path forms its own root.
    let root = directory
        .strip_suffix(relative.as_str())
        .filter(|root| root.is_empty() || root.ends_with('/'))
        .unwrap_or(directory);
    Some(ModuleFile {
        name: module.join(".").into(),
        root: root.into(),
        package,
        stub: extension.is_stub(),
    })
}

/// The name of the module that `module` names as `from` writes it.
fn written_module(from: &File<'_>, module: &str) -> Option<String> {
    let identity = from.qualified_target(".")?.admitted_identity()?;
    let logical_path = identity.path();
    let anchor = importable_namespace(&logical_path).unwrap_or_default();
    let package = from
        .document
        .path
        .as_str()
        .rsplit('/')
        .next()
        .is_some_and(|name| matches!(name, "__init__.py" | "__init__.pyi"));
    Some(python_import_target(anchor, package, module)?.join("."))
}

/// A name a module binds, by the module's path.
type ModuleName<'name> = (&'name str, &'name str);

/// What covers a Python file beside its module.
#[derive(Clone, Copy)]
pub(super) enum WholeFile {
    /// Nothing else.
    Module,
    /// The one definition of the file, by its name.
    Definition(ByteRange),
    /// One comprehension, generator expression or lambda.
    Expression,
}

/// A scope that binds a name: its range, and whether it is the module.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Scope {
    range: ByteRange,
    module: bool,
}

impl Scope {
    fn of(file: &File<'_>, binding: &StaticBinding) -> Self {
        Self {
            range: binding.scope,
            module: file.python_module_binding(binding),
        }
    }

    /// Whether this scope holds `other`. A module holds every other scope of its file.
    fn holds(self, other: Self) -> bool {
        if other.module {
            self.module
        } else {
            self.module || self.range.encloses(other.range)
        }
    }
}

/// A lookup that can distinguish a missing fact from a known refusal.
pub(super) enum Lookup<T> {
    Unknown,
    NoClass,
    Known(T),
}

impl<T> Lookup<T> {
    fn into_option(self) -> Option<T> {
        match self {
            Self::Known(value) => Some(value),
            Self::Unknown | Self::NoClass => None,
        }
    }
}

impl<'source> Lookup<Value<'source>> {
    fn of(value: Option<Value<'source>>) -> Self {
        match value {
            None => Self::Unknown,
            Some(Value::NoClass) => Self::NoClass,
            Some(value) => Self::Known(value),
        }
    }

    fn value(self) -> Option<Value<'source>> {
        match self {
            Self::Unknown => None,
            Self::NoClass => Some(Value::NoClass),
            Self::Known(value) => Some(value),
        }
    }
}

#[derive(Clone)]
enum Value<'source> {
    NoClass,
    Symbol(Target<'source>),
    Instance(Target<'source>),
    /// An instance of `class` that `isinstance` checks found to be one of each class of
    /// `checked` too. None of the classes is an ancestor of another.
    Checked {
        class: Target<'source>,
        checked: Vec<Target<'source>>,
    },
    // A member retains its declaration separately from its receiver value.
    Member {
        declaration: Target<'source>,
        assigned: Target<'source>,
        /// The class of the instance, for an attribute that a method assigns.
        class: Option<Target<'source>>,
    },
    Module(String),
}

#[derive(Clone, Copy)]
enum ReceiverJoin {
    All,
    NonNone,
}

impl<'source> Index<'source> {
    pub(super) fn edge_python_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let previous = work.python_importing;
        work.python_importing = file.python_function_body(call.callee_range).is_none();
        let result = self.python_call_target(file, call, work);
        work.python_importing = previous;
        result
    }

    fn python_call_target(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if matches!(call.callee, StaticCallee::Unsupported) {
            return None;
        }
        let target = match call.callee {
            StaticCallee::Member { receiver, member } if is_super(file.text(receiver)?) => {
                self.python_super_member(file, call, receiver, member, work)?
            }
            _ => self.edge_python_name(file, call.callee_range, work)?,
        };
        // A stub declaration gives type evidence alone; a call binds at runtime.
        self.python_callable_alias(target, work).filter(|target| {
            PythonExtension::split(target.file.path.as_str())
                .is_none_or(|(_, extension)| !extension.is_stub())
        })
    }

    /// A local name bound more than once in one callable scope, by assignments that all
    /// produce an instance of the same class, holds that instance wherever it is read: in
    /// every branch and on every loop iteration. Returns the earliest available binding.
    fn python_receiver_join(
        &self,
        file: &File<'source>,
        scope: Scope,
        candidates: impl Iterator<Item = &'source StaticBinding>,
        work: &mut Work,
    ) -> Option<&'source StaticBinding> {
        if scope.module || file.class_scopes.contains(&scope.range) {
            return None;
        }
        self.python_agreed_receiver(file, candidates, ReceiverJoin::All, work)
    }

    fn python_agreed_receiver(
        &self,
        file: &File<'source>,
        candidates: impl Iterator<Item = &'source StaticBinding>,
        mode: ReceiverJoin,
        work: &mut Work,
    ) -> Option<&'source StaticBinding> {
        let named = |class: Target<'source>| {
            let name = class.symbol.qualified_name.as_str();
            (class.file.path.as_str(), name)
        };
        let mut agreed = None;
        let mut selected: Option<&StaticBinding> = None;
        let mut count = 0_usize;
        let mut has_none = false;
        for binding in candidates {
            work.charge();
            if matches!(mode, ReceiverJoin::NonNone)
                && matches!(binding.kind, StaticBindingKind::PythonNone { .. })
            {
                has_none = true;
                continue;
            }
            if !matches!(
                binding.kind,
                StaticBindingKind::PythonAnnotation { .. }
                    | StaticBindingKind::PythonInstance { .. }
                    | StaticBindingKind::PythonAlias { .. }
                    | StaticBindingKind::PythonElement { .. }
                    | StaticBindingKind::PythonUnpacked { .. }
            ) {
                return None;
            }
            let asked = lookups::Asked::binding(binding);
            let value = self.python_once(file, asked, work, |work| {
                let value = self.binding_value(file, binding, work)?;
                self.python_receiver(value, work)
            })?;
            let class = match value {
                Value::Instance(class) => (named(class), Vec::new()),
                Value::Checked { class, checked } => {
                    (named(class), checked.into_iter().map(named).collect())
                }
                Value::NoClass | Value::Symbol(_) | Value::Member { .. } | Value::Module(_) => {
                    return None;
                }
            };
            if agreed.as_ref().is_some_and(|agreed| *agreed != class) {
                return None;
            }
            agreed = Some(class);
            count += 1;
            if selected.is_none_or(|earliest| binding.available_from < earliest.available_from) {
                selected = Some(binding);
            }
        }
        let has_agreement = match mode {
            ReceiverJoin::All => count > 1,
            ReceiverJoin::NonNone => has_none,
        };
        has_agreement.then_some(selected?)
    }

    /// A class base names a class, directly or through unchanged aliases; other values stay
    /// unresolved.
    pub(super) fn edge_python_base(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let earlier = work.python_importing;
        work.python_importing = file.python_function_body(range).is_none();
        let base = self
            .edge_python_name(file, range, work)
            .and_then(|target| self.python_callable_alias(target, work))
            .filter(|target| target.symbol.kinds.contains(&SymbolKind::Constructible));
        work.python_importing = earlier;
        base
    }

    /// Follows unchanged variable aliases (`alias = target`) to the callable or class they name.
    fn python_callable_alias(
        &self,
        mut target: Target<'source>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let mut visited = BTreeSet::new();
        loop {
            if target.symbol.kinds.contains(&SymbolKind::Callable)
                || target.symbol.kinds.contains(&SymbolKind::Constructible)
            {
                return Some(target);
            }
            let name = target.symbol.name_range?;
            if !visited.insert((target.file.path.as_str(), name.start)) {
                return None;
            }
            if let Some(class) = self.python_alias_class(target) {
                return work.python_lookup(|_| Some(class));
            }
            let file = self.files.declaring(target)?;
            let StaticBindingKind::PythonAlias { value } = *file.python_values.get(&name.end)?
            else {
                return None;
            };
            target = self.edge_python_name(file, value, work)?;
        }
    }

    fn python_super_member(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        receiver: ByteRange,
        member: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        for binding in file
            .by_name
            .get(PythonBuiltin::Super.as_str())
            .into_iter()
            .flatten()
        {
            if binding.scope.contains(receiver.start) {
                return None;
            }
        }
        if !matches!(
            self.python_read(file, PythonBuiltin::Super.as_str(), receiver.start, work),
            Read::Missing
        ) {
            return None;
        }
        let caller = file.enclosing_callable(call.range)?;
        let receivers = file.python_receivers.get(&caller.symbol.item_range)?;
        for &binding in receivers {
            work.charge();
            if let StaticBindingKind::PythonReceiver { class_name } = binding.kind {
                let selected = edge_python_binding(
                    self,
                    file,
                    file.text(binding.name)?,
                    call.range.start,
                    work,
                )?;
                if selected != binding {
                    return None;
                }
                let class = file.target_at(class_name)?;
                // The search starts behind the class in the order of the object's own class,
                // which can put another one between the class and its bases.
                let own = self.python_own_receiver(class, caller, work)?;
                // `super()` reads class slots; an attribute of the instance is none of them.
                return self
                    .python_member_behind(own, class, file.text(member)?, work)
                    .ok()
                    .flatten();
            }
        }
        None
    }

    pub(super) fn edge_python_name(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.python_name_value(file, range, work)
            .and_then(|value| self.value_target(value))
    }

    fn python_name(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        let (value, suffix) = self.python_name_start(file, range, work)?;
        let mut value = value;
        for member in suffix
            .split('.')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            work.charge();
            value = match value {
                Value::Module(name) => match self
                    .python
                    .module_path(&name)
                    .and_then(|path| self.files.names(path))
                {
                    Some(file) => self.export_value(file, member, work)?,
                    None => self.module_value(&format!("{name}.{member}"))?,
                },
                value => self.python_member_value(value, member, work)?,
            };
        }
        Some(value)
    }

    fn python_name_start(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<(Value<'source>, &'source str)> {
        work.charge();
        let call = file.python_longest_call(range);
        if let Some(operation) = file
            .python_longest_operation(range)
            .filter(|operation| call.is_none_or(|call| call.range.end < operation.range.end))
        {
            let value = self.python_operation_value(file, operation, work)?;
            if operation.range.end == range.end {
                return Some((value, ""));
            }
            let rest = file.text(ByteRange {
                start: operation.range.end,
                end: range.end,
            })?;
            let rest = rest.trim();
            if rest.is_empty() {
                return Some((value, rest));
            }
            return Some((value, rest.strip_prefix('.')?));
        }
        if let Some(call) = call {
            let callable = self.edge_python_call(file, call, work);
            let value = self.python_called_value(file, call.callee_range, callable, work)?;
            let rest = file
                .text(ByteRange {
                    start: call.range.end,
                    end: range.end,
                })?
                .trim();
            return Some((value, rest.strip_prefix('.')?));
        }
        let mut names = file.text(range)?.splitn(2, '.').map(str::trim);
        let name = names.next()?;
        let value = match self.python_read(file, name, range.start, work) {
            Read::Binding(binding) => self.binding_value(file, binding, work),
            Read::Star(module) => self.export_value(module, name, work),
            Read::Missing | Read::Blocked => None,
        };
        let value = self.python_checked_value(file, name, range.start, value, work)?;
        Some((value, names.next().unwrap_or("")))
    }

    pub(super) fn edge_python_binding_target(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let earlier = work.python_importing;
        work.python_importing = file.python_function_body(binding.name).is_none();
        let found = self.python_import_target_binding(file, binding, work);
        work.python_importing = earlier;
        found
    }

    fn python_import_target_binding(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if !matches!(binding.kind, StaticBindingKind::PythonModule { .. })
            && let Some(target) = self
                .binding_value(file, binding, work)
                .and_then(|value| self.value_target(value))
        {
            return Some(target);
        }
        let module = match binding.kind {
            StaticBindingKind::PythonModule { module } => file.text(module)?.to_owned(),
            StaticBindingKind::PythonImport { module, .. } => {
                written_module(file, file.text(module)?)?
            }
            _ => return self.value_target(self.binding_value(file, binding, work)?),
        };
        self.module_value(&module)
            .and_then(|value| self.value_target(value))
    }

    /// Keeps the written module when the named import resolves across a re-export.
    pub(super) fn python_written_import(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        terminal: Target<'source>,
        original: &StaticOccurrence,
    ) -> Option<StaticOccurrence> {
        let StaticBindingKind::PythonImport {
            module,
            export: Some(_),
        } = binding.kind
        else {
            return None;
        };
        if terminal.symbol.kind == "module" {
            return None;
        }
        let name = written_module(file, file.text(module)?)?;
        let written = self.files.names(self.python.module_path(&name)?)?;
        if self
            .python
            .same_module(terminal.file.path.as_str(), written.document.path.as_str())
        {
            return None;
        }
        let mut occurrence = self.occurrence(
            file,
            module,
            module,
            rift_core::ReferenceRole::Import,
            written.qualified_target(".")?,
        )?;
        occurrence.edge_from = Some(original.edge_from.as_ref()?.clone());
        Some(occurrence)
    }

    /// Resolves the module token that precedes each established wildcard import of `file`.
    fn python_wildcard_modules(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut super::StaticResolution,
    ) {
        for binding in file.facts.bindings() {
            let StaticBindingKind::PythonImport {
                module,
                export: None,
            } = binding.kind
            else {
                continue;
            };
            if file
                .text(binding.name)
                .is_none_or(|text| !PythonKeyword::Star.matches(text))
                || file
                    .text(module)
                    .is_none_or(|name| name.bytes().all(|byte| byte == b'.'))
            {
                continue;
            }
            work.charge();
            if file.inactive(binding.name) {
                continue;
            }
            if let Some((_, Some(target))) = self.import_target(file, binding, work)
                && target.symbol.kind == "module"
                && let Some(mut site) = self.occurrence(
                    file,
                    module,
                    module,
                    rift_core::ReferenceRole::Import,
                    target,
                )
                && let Some(source) = file.qualified_target(".")
                && let Some(from) = self.python_identity(file, module, source)
            {
                site.edge_from = Some(from);
                result.record(Some(site));
            }
        }
    }

    pub(super) fn python_import_qualifier(
        &self,
        file: &File<'source>,
        site: PythonImportQualifier<'source>,
    ) -> Option<StaticOccurrence> {
        let text = file.text(site.module)?;
        if text.bytes().all(|byte| byte == b'.') {
            return None;
        }
        let name = written_module(file, text)?;
        let written = self.files.names(self.python.module_path(&name)?)?;
        let target = written.qualified_target(".")?;
        if site.terminal.symbol.kind == "module" && site.terminal.file.path == target.file.path {
            return None;
        }
        let mut occurrence = self.occurrence(
            file,
            site.module,
            site.module,
            rift_core::ReferenceRole::Import,
            target,
        )?;
        occurrence.edge_from = Some(site.from);
        Some(occurrence)
    }

    fn value_target(&self, value: Value<'source>) -> Option<Target<'source>> {
        match value {
            Value::Symbol(target)
            | Value::Member {
                declaration: target,
                ..
            } => Some(target),
            Value::NoClass | Value::Instance(_) | Value::Checked { .. } => None,
            Value::Module(name) => self
                .files
                .names(self.python.module_path(&name)?)?
                .qualified_target("."),
        }
    }

    fn binding_value(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        if let StaticBindingKind::PythonAnnotation { annotation } = binding.kind {
            return file.target_at(binding.name).map(Value::Symbol).or_else(|| {
                self.python_annotation(file, annotation, work)
                    .map(Value::Instance)
            });
        }
        self.declaration_value(file, binding, work)
    }

    fn declaration_value(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        let declared = self.declared_value(file, binding, work);
        if declared.is_some() {
            return declared;
        }
        // Not every target that holds one of several values has a declaration.
        match binding.kind {
            StaticBindingKind::PythonElement { .. }
            | StaticBindingKind::PythonUnpacked { .. }
            | StaticBindingKind::PythonInstance { .. }
            | StaticBindingKind::PythonAlias { .. } => {
                self.python_assigned_value(file, binding.kind, work)
            }
            _ => None,
        }
    }

    /// The value a binding declares or imports, without the container a name iterates or
    /// unpacks.
    fn declared_value(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        match binding.kind {
            StaticBindingKind::Local
            | StaticBindingKind::Shadow
            | StaticBindingKind::PythonNone { .. }
            | StaticBindingKind::PythonEmptyList
            | StaticBindingKind::PythonInstance { .. }
            | StaticBindingKind::PythonAlias { .. }
            | StaticBindingKind::PythonElement { .. }
            | StaticBindingKind::PythonUnpacked { .. }
            | StaticBindingKind::PythonFunction { .. } => {
                file.target_at(binding.name).map(Value::Symbol)
            }
            StaticBindingKind::PythonReceiver { class_name } => {
                let class = file.target_at(class_name)?;
                let method = file.enclosing_callable(binding.name)?;
                let class = self.python_own_receiver(class, method, work)?;
                Some(if method.symbol.kinds.contains(&SymbolKind::Static) {
                    Value::Symbol(class)
                } else {
                    Value::Instance(class)
                })
            }
            StaticBindingKind::PythonImport { module, export } => {
                let name = written_module(file, file.text(module)?)?;
                if let Some(export) = export {
                    let exported = file.text(export)?;
                    if let Some(path) = self.python.module_path(&name) {
                        self.export_value(self.files.names(path)?, exported, work)
                    } else {
                        self.module_value(&format!("{name}.{exported}"))
                    }
                } else {
                    self.module_value(&name)
                }
            }
            StaticBindingKind::PythonModule { module } => {
                // Importing a dotted path binds its first component.
                let name = file.text(module)?.split('.').next()?;
                self.module_value(name)
            }
            _ => None,
        }
    }

    /// Where each name `file` imports leads. A name another file writes to is no link:
    /// whether its slot is available depends on the writer.
    pub(super) fn python_links(&self, file: &File<'source>, work: &mut Work) -> Vec<Link> {
        let mut names = BTreeSet::new();
        for binding in file.facts.bindings() {
            work.charge();
            if matches!(
                binding.kind,
                StaticBindingKind::PythonImport {
                    export: Some(_),
                    ..
                }
            ) {
                names.extend(file.text(binding.name));
            }
        }
        let path = file.document.path.as_str();
        names
            .into_iter()
            .map(|name| {
                work.charge();
                let target = self.imported_name((path, name), work);
                Link {
                    name: name.into(),
                    target: target.map(|(path, name)| (path.into(), name.into())),
                }
            })
            .collect()
    }

    /// The name of a selected module that the one binding of `name` imports.
    fn imported_name(
        &self,
        (path, name): ModuleName<'source>,
        work: &mut Work,
    ) -> Option<ModuleName<'source>> {
        if self.python.writes_to(name) {
            return None;
        }
        let file = self.files.names(path)?;
        let bindings = file.by_name.get(name)?.iter().copied();
        let root = bindings.filter(|binding| file.python_module_binding(binding));
        let binding = self.python_binding_group(file, root, work)?;
        let StaticBindingKind::PythonImport {
            module,
            export: Some(export),
        } = binding.kind
        else {
            return None;
        };
        // A later star import can replace the name, which each reader of the name weighs.
        if file.python_star_follows(binding) {
            return None;
        }
        let module = written_module(file, file.text(module)?)?;
        let exported = file.text(export)?;
        let target = self.python.module_path(&module)?;
        // A package importing a name from itself binds its submodule.
        if self.python.same_module(target, path) && exported == name {
            return None;
        }
        let target = self.python_export_file(self.files.names(target)?, exported, work)?;
        Some((target.document.path.as_str(), exported))
    }

    fn module_value(&self, name: &str) -> Option<Value<'source>> {
        (self.python.module_path(name).is_some() || self.python.names_package(name))
            .then(|| Value::Module(name.to_owned()))
    }

    /// Selects the physical file declaring a name of a module with an adjacent stub.
    fn python_export_file<'index>(
        &'index self,
        implementation: &'index File<'source>,
        name: &str,
        work: &mut Work,
    ) -> Option<&'index File<'source>> {
        let path = implementation.document.path.as_str();
        let Some(stub) = self.python.stub(path) else {
            return Some(implementation);
        };
        if implementation.document.facts.has_errors()
            || implementation.python_globals.contains_key(name)
            || implementation.python_module_unread()
            || !matches!(
                self.python_star_export(implementation, name, work),
                StarName::None
            )
        {
            return Some(implementation);
        }
        for binding in implementation.by_name.get(name).into_iter().flatten() {
            work.charge();
            if implementation.python_module_binding(binding) {
                return Some(implementation);
            }
        }
        self.files.names(stub)
    }

    fn export_value<'index>(
        &'index self,
        mut file: &'index File<'source>,
        mut name: &'index str,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        file = self.python_export_file(file, name, work)?;
        let (path, imported) = self.python.follow(file.document.path.as_str(), name)?;
        file = self.files.names(path)?;
        name = imported;
        let mut open = names::OpenNames::default();
        let mut scratch = crate::resolution_budget::Scratch::new();
        loop {
            scratch.reserve(
                6 * size_of::<ModuleName<'_>>(),
                file.document.path.as_str(),
                name,
            )?;
            if file.python_module_unread() {
                return None;
            }
            let at = (file.document.path.as_str(), name);
            let is_back = open.contains(at);
            if is_back {
                let before = open.behind(at)?;
                file = self.files.names(before.0)?;
                name = before.1;
            } else {
                open.push(at);
            }
            if !is_back
                && let StarName::Module(module) = self.python_star_passed_on(file, name, work)
            {
                if !self.python_module_slot_available(file, name, work) {
                    return None;
                }
                open.star(at);
                file = self.python_export_file(module, name, work)?;
                continue;
            }
            let identity = file.qualified_target(".")?.admitted_identity()?;
            let module = importable_namespace(&identity.path())?.join(".");
            if !file.python_module_binds(name) {
                return self.module_value(&format!("{module}.{name}"));
            }
            let bindings = file.by_name.get(name).into_iter().flatten().copied();
            let root = bindings.filter(|binding| file.python_module_binding(binding));
            let binding = self
                .python_binding_group(file, root.clone(), work)
                .or_else(|| self.python_agreed_import(file, root, None, work))?;
            let callable = file.target_at(binding.name).is_some_and(|target| {
                target.symbol.kinds.contains(&SymbolKind::Callable)
                    || target.symbol.kinds.contains(&SymbolKind::Constructible)
            });
            if (callable
                || matches!(
                    binding.kind,
                    StaticBindingKind::PythonImport { .. } | StaticBindingKind::PythonModule { .. }
                ))
                && !self.python_module_slot_available(file, name, work)
            {
                return None;
            }
            match binding.kind {
                StaticBindingKind::Local
                | StaticBindingKind::Shadow
                | StaticBindingKind::PythonAnnotation { .. }
                | StaticBindingKind::PythonInstance { .. }
                | StaticBindingKind::PythonAlias { .. }
                | StaticBindingKind::PythonElement { .. }
                | StaticBindingKind::PythonUnpacked { .. }
                | StaticBindingKind::PythonEmptyList
                | StaticBindingKind::PythonFunction { .. } => {
                    return file.target_at(binding.name).map(Value::Symbol);
                }
                StaticBindingKind::PythonImport { module, export } => {
                    let module = written_module(file, file.text(module)?)?;
                    let Some(export) = export else {
                        return self.module_value(&module);
                    };
                    let exported = file.text(export)?;
                    let Some(path) = self.python.module_path(&module) else {
                        return self.module_value(&format!("{module}.{exported}"));
                    };
                    if self.python.same_module(path, file.document.path.as_str())
                        && exported == name
                    {
                        // A package importing a name from itself binds its submodule.
                        return self.module_value(&format!("{module}.{exported}"));
                    }
                    name = exported;
                    file = self.python_export_file(self.files.names(path)?, name, work)?;
                }
                StaticBindingKind::PythonModule { module } => {
                    return self.module_value(file.text(module)?.split('.').next()?);
                }
                _ => return None,
            }
        }
    }
}

impl<'source> File<'source> {
    /// Whether the module binds `name`, itself or in a function that declares it `global`. A
    /// local name of a function or a member of a class is none of the module.
    fn python_module_binds(&self, name: &str) -> bool {
        let mut bindings = self.by_name.get(name).into_iter().flatten();
        self.python_globals.contains_key(name)
            || bindings.any(|binding| self.python_module_binding(binding))
    }

    /// The longest call that starts where `range` starts and lies inside it.
    fn python_longest_call(&self, range: ByteRange) -> Option<&'source StaticCall> {
        let calls = self.python_calls.get(&range.start)?;
        let inside = calls.partition_point(|call| call.range.end <= range.end);
        calls.get(..inside)?.last().copied()
    }
}

fn is_super(text: &str) -> bool {
    text.strip_prefix(PythonBuiltin::Super.as_str())
        .and_then(|rest| rest.trim().strip_prefix('('))
        .and_then(|rest| rest.trim().strip_suffix(')'))
        .is_some_and(|arguments| arguments.trim().is_empty())
}

fn edge_python_binding<'source>(
    index: &Index<'source>,
    file: &File<'source>,
    name: &str,
    position: u64,
    work: &mut Work,
) -> Option<&'source StaticBinding> {
    match index.python_binding(file, name, position, work) {
        Binding::Found(binding) => Some(binding),
        Binding::Missing | Binding::Blocked => None,
    }
}

/// The scope one position reads a name in.
struct NameScope {
    scope: Scope,
    /// The innermost scope that redirects this name with `global` or `nonlocal`.
    redirected: Option<Scope>,
    /// Whether a scope that declares the name `global` or `nonlocal` binds it as well.
    rebound: bool,
}

impl NameScope {
    /// A definite deletion in the body that redirects the name to an enclosing scope.
    fn redirected_deletion(
        &self,
        file: &File<'_>,
        name: &str,
        position: u64,
        work: &mut Work,
    ) -> Option<(Scope, u64)> {
        let scope = self.redirected?;
        let end = file.python_deletion_before(name, scope, position, work)?;
        Some((scope, end))
    }
}

enum ScopeLookup {
    Found(NameScope),
    /// No scope the read reaches binds the name.
    Missing,
    /// The work ended or the declarations of the name conflict.
    Blocked,
}

impl<'source> Index<'source> {
    /// The binding a read of `name` at `position` selects; missing when no scope the read
    /// reaches binds the name, and blocked when a star import binds it.
    pub(super) fn python_binding(
        &self,
        file: &File<'source>,
        name: &str,
        position: u64,
        work: &mut Work,
    ) -> Binding<'source> {
        match self.python_read(file, name, position, work) {
            Read::Binding(binding) => Binding::Found(binding),
            Read::Missing => Binding::Missing,
            Read::Star(_) | Read::Blocked => Binding::Blocked,
        }
    }

    /// The binding of the scopes a read of `name` at `position` reaches, without the names
    /// star imports bind.
    fn python_scope_read(
        &self,
        file: &File<'source>,
        name: &str,
        position: u64,
        work: &mut Work,
    ) -> Binding<'source> {
        if file.blocked(position) {
            return Binding::Blocked;
        }
        let Some(end) = position.checked_add(1) else {
            return Binding::Blocked;
        };
        let around = ByteRange {
            start: position,
            end,
        };
        let bindings = &file.bindings_around(name, around).collect::<Vec<_>>();
        let selected = match file.python_scope(bindings, position, work) {
            ScopeLookup::Found(selected) => selected,
            ScopeLookup::Missing => return Binding::Missing,
            ScopeLookup::Blocked => return Binding::Blocked,
        };
        if file.python_unread_between(selected.scope.range, position) {
            return Binding::Blocked;
        }
        // A write redirected by global can replace a module binding even when
        // the damaged suite is outside the chain of scopes around this read.
        if selected.scope.module
            && file.document.facts.has_errors()
            && file.python_globals.get(name).is_some_and(|writes| {
                writes.iter().any(|write| {
                    work.charge();
                    file.python_unread_between(write.scope, write.name.start)
                })
            })
        {
            return Binding::Blocked;
        }
        self.python_scope_binding(file, name, &selected, bindings, position, work)
            .map_or(Binding::Blocked, Binding::Found)
    }

    /// The binding of `scope` that a read at `position` selects.
    fn python_scope_binding(
        &self,
        file: &File<'source>,
        name: &str,
        selected: &NameScope,
        bindings: &[&'source StaticBinding],
        position: u64,
        work: &mut Work,
    ) -> Option<&'source StaticBinding> {
        // After a definite deletion, only assignments in the deleting body can restore
        // the binding before this use, even when it is stored in an enclosing scope.
        let (scope, deletion) = match selected.redirected_deletion(file, name, position, work) {
            Some((scope, end)) => (scope, Some(end)),
            None if selected.rebound => return None,
            None => (
                selected.scope,
                file.python_deletion_before(name, selected.scope, position, work),
            ),
        };

        let later = match binding_order(file, bindings, scope, position, work) {
            BindingOrder::EarlierTarget(binding) => return Some(binding),
            BindingOrder::Later(later) => later,
        };
        let candidates = bindings.iter().copied().filter(|binding| {
            Scope::of(file, binding) == scope
                && !later.contains(&binding.name.start)
                && deletion.is_none_or(|end| {
                    end <= binding.name.start
                        && binding.name.end <= position
                        && match binding.kind {
                            StaticBindingKind::PythonAnnotation { annotation } => {
                                file.python_annotated_value(binding, annotation)
                            }
                            _ => true,
                        }
                })
        });
        let around = candidates.clone();
        let selected = match self.python_binding_group(file, candidates.clone(), work) {
            Some(selected) => selected,
            None => self
                .python_receiver_join(file, scope, candidates.clone(), work)
                .or_else(|| {
                    self.python_guarded_receiver(file, name, scope, position, candidates, work)
                })
                .or_else(|| self.python_agreed_import(file, around, Some(position), work))?,
        };
        (selected.available_from <= position).then_some(selected)
    }
}

impl File<'_> {
    /// Whether unread text can hold module bindings that no name tells: a star import.
    pub(super) fn python_module_unread(&self) -> bool {
        if self.unread_ranges.is_empty() {
            return self
                .unsupported()
                .any(|unread| self.python_whole_range() == Some(*unread));
        }
        self.python_whole_range().is_some_and(|whole| {
            self.unread_around(whole.start, whole.end)
                .any(|unread| unread == whole)
        })
    }

    /// Whether a damaged class can hold members that no name tells.
    fn python_class_unread(&self, class: &SyntaxSymbol) -> bool {
        let class = class.item_range;
        self.unread_around(class.start, class.end)
            .any(|unread| unread == class)
    }

    /// Whether a damaged file has unread text in a scope from the one at `selected` to the
    /// one at `position`. It can bind any name again.
    fn python_unread_between(&self, selected: ByteRange, position: u64) -> bool {
        self.unread_around(position, position.saturating_add(1))
            .any(|unread| {
                selected.encloses(unread)
                    && !(self.class_scopes.contains(&unread)
                        && self.python_class_hidden(unread, position))
            })
    }

    /// Whether `position` lies in a scope of its own inside `outer`, a definition of a
    /// damaged file with unread text. A read there asks each scope up to the binding.
    pub(super) fn python_inner_scope(&self, outer: ByteRange, position: u64) -> bool {
        if !self.document.facts.has_errors()
            || self.language != Some(ShippedLanguage::Python)
            || self.python_whole_range() == Some(outer)
        {
            return false;
        }
        let is_definition = self.class_scopes.contains(&outer)
            || self
                .callable_at(outer.start, outer.end)
                .is_some_and(|symbol| symbol.item_range == outer);
        if !is_definition {
            return false;
        }
        let end = position.saturating_add(1);
        let nested = |inner: ByteRange| {
            outer != inner
                && outer.encloses(inner)
                && !self.python_evaluated_outside(inner, position)
        };
        self.callable_at(position, end).is_some_and(|symbol| {
            nested(symbol.item_range)
                && symbol
                    .body_range
                    .is_some_and(|body| body.contains(position))
        }) || self.classes.resolve(position, end).is_some_and(|symbol| {
            nested(symbol.item_range)
                && symbol
                    .body_range
                    .is_some_and(|body| body.contains(position))
        }) || self
            .python_expressions
            .resolve(position, end)
            .is_some_and(|&scope| nested(scope))
    }

    /// The last deletion before a read in the same function and block.
    fn python_deletion_before(
        &self,
        name: &str,
        scope: Scope,
        position: u64,
        work: &mut Work,
    ) -> Option<u64> {
        self.by_name.record(name);
        let deletions = self.python_deletions.get(&(name, scope.range))?;
        let end = position.checked_add(1)?;
        let callable = self.enclosing_callable(ByteRange {
            start: position,
            end,
        })?;
        if callable.symbol.item_range != scope.range
            || callable
                .symbol
                .body_range
                .is_none_or(|body| !body.contains(position))
            || self.python_expressions.resolve(position, end).is_some()
        {
            return None;
        }
        let mut latest = None;
        for deletion in deletions {
            work.charge();
            if deletion.name.end <= position && deletion.block.contains(position) {
                latest = latest.max(Some(deletion.name.end));
            }
        }
        latest
    }

    /// The scope a read at `position` finds a name of `bindings` in.
    fn python_scope(
        &self,
        bindings: &[&StaticBinding],
        position: u64,
        work: &mut Work,
    ) -> ScopeLookup {
        let mut excluded = BTreeSet::new();
        let mut global = false;
        let mut nonlocal = false;
        let mut rebound = false;
        let mut redirected = None;
        loop {
            let mut best: Option<Scope> = None;
            for &binding in bindings {
                work.charge();
                let scope = Scope::of(self, binding);
                if !scope.range.contains(position)
                    || excluded.contains(&scope)
                    || (global && !scope.module)
                    || (nonlocal && scope.module)
                    || (!scope.module
                        && (self.python_evaluated_outside(scope.range, position)
                            || (self.class_scopes.contains(&scope.range)
                                && self.python_class_hidden(scope.range, position))))
                {
                    continue;
                }
                if best.is_none_or(|best| best.holds(scope)) {
                    best = Some(scope);
                }
            }
            let Some(scope) = best else {
                return ScopeLookup::Missing;
            };
            let mut declaration = None;
            let mut selected = false;
            for &binding in bindings {
                work.charge();
                if Scope::of(self, binding) != scope {
                    continue;
                }
                match binding.kind {
                    StaticBindingKind::PythonGlobal => declaration = Some(true),
                    StaticBindingKind::PythonNonlocal => declaration = Some(false),
                    _ => {
                        selected = true;
                    }
                }
            }
            let Some(is_global) = declaration else {
                return ScopeLookup::Found(NameScope {
                    scope,
                    redirected,
                    rebound,
                });
            };
            if global || (nonlocal && is_global) {
                return ScopeLookup::Blocked;
            }
            redirected.get_or_insert(scope);
            rebound |= selected;
            excluded.insert(scope);
            global = is_global;
            nonlocal = !is_global;
        }
    }

    /// Whether the code at `position` runs in a function, class, lambda, comprehension or
    /// generator expression inside `class`, whose names it does not read.
    fn python_class_hidden(&self, class: ByteRange, position: u64) -> bool {
        let end = position.saturating_add(1);
        let runs = |callable: &SyntaxSymbol| {
            class.encloses(callable.item_range)
                && callable
                    .body_range
                    .is_some_and(|body| body.contains(position))
        };
        let callable = match self.callables_containing(position, end) {
            Some(mut around) => around.any(runs),
            None => self.callable_at(position, end).is_some_and(runs),
        };
        let nested = |inner: &&SyntaxSymbol| {
            let inner = inner.item_range;
            class != inner
                && class.encloses(inner)
                && inner.contains(position)
                && !self.python_evaluated_outside(inner, position)
        };
        callable
            || match self.classes.containing(position, end) {
                Some(mut around) => around.any(nested),
                None => self.classes.resolve(position, end).is_some_and(nested),
            }
            || self
                .python_expressions
                .containing(position, end)
                .into_iter()
                .flatten()
                .any(|expression| {
                    class.encloses(*expression)
                        && !self.python_evaluated_outside(*expression, position)
                })
    }
}

enum BindingOrder<'source> {
    /// A target in this assignment has already replaced all earlier bindings.
    EarlierTarget(&'source StaticBinding),
    /// The positions of bindings that cannot have run before the read.
    Later(BTreeSet<u64>),
}

/// Which bindings of one name can have run before a read at `position`.
///
/// In the body of the callable whose scope holds the name, and in module code outside callable
/// bodies and annotations, a binding that starts after the read cannot have run yet unless a
/// loop holds both, or the read sits in a lambda, comprehension or generator expression.
fn binding_order<'source>(
    file: &File<'_>,
    bindings: &[&'source StaticBinding],
    scope: Scope,
    position: u64,
    work: &mut Work,
) -> BindingOrder<'source> {
    let mut later = BTreeSet::new();
    let end = position.saturating_add(1);
    let callable = file.enclosing_callable(ByteRange {
        start: position,
        end,
    });
    let in_body = callable.is_some_and(|callable| {
        let body = callable.symbol.body_range;
        body.is_some_and(|body| body.contains(position))
    });
    let ordered = ((in_body
        && !scope.module
        && callable.is_some_and(|callable| callable.symbol.item_range == scope.range))
        || (scope.module && !in_body && !file.in_python_annotation(position)))
        && file.python_expressions.resolve(position, end).is_none();
    if !ordered {
        return BindingOrder::Later(later);
    }
    let mut earlier: Option<&StaticBinding> = None;
    for &binding in bindings {
        work.charge();
        if Scope::of(file, binding) != scope || binding.available_from <= position {
            continue;
        }
        if file.python_earlier_target(binding, position) {
            if earlier.is_none_or(|last| last.name.start < binding.name.start) {
                earlier = Some(binding);
            }
            continue;
        }
        let repeated = file
            .facts
            .loops()
            .iter()
            .any(|range| range.contains(position) && range.contains(binding.name.start));
        if !repeated {
            later.insert(binding.name.start);
        }
    }
    earlier.map_or(BindingOrder::Later(later), BindingOrder::EarlierTarget)
}

impl File<'_> {
    /// Whether `position` is in a part of `scope`, a scope or a loop, that runs once outside it.
    fn python_evaluated_outside(&self, scope: ByteRange, position: u64) -> bool {
        // The parts of one scope are disjoint. Check the last one that starts by this position.
        self.python_evaluated_outside
            .range((scope, 0)..=(scope, position))
            .next_back()
            .is_some_and(|(_, &end)| position < end)
    }

    /// Whether an annotated name is assigned as well: an assignment with a value extends past
    /// its annotation.
    fn python_annotated_value(&self, binding: &StaticBinding, annotation: ByteRange) -> bool {
        self.target_at(binding.name)
            .is_some_and(|target| annotation.end < target.symbol.item_range.end)
    }

    /// Whether `name` is one variable at both positions, through `global` and `nonlocal`.
    /// Where nothing tells, it is.
    fn python_same_variable(
        &self,
        name: &str,
        (first, second): (ByteRange, ByteRange),
        work: &mut Work,
    ) -> bool {
        let mut scope = |around: ByteRange| {
            let bindings = self.bindings_around(name, around).collect::<Vec<_>>();
            self.python_scope(&bindings, around.start, work)
        };
        match (scope(first), scope(second)) {
            (ScopeLookup::Found(first), ScopeLookup::Found(second)) => first.scope == second.scope,
            (ScopeLookup::Found(_), ScopeLookup::Missing)
            | (ScopeLookup::Missing, ScopeLookup::Found(_)) => false,
            (ScopeLookup::Missing, ScopeLookup::Missing)
            | (ScopeLookup::Blocked, _)
            | (_, ScopeLookup::Blocked) => true,
        }
    }

    /// Whether the binding at `bound`, which takes effect behind a read at `position`, can run
    /// between the check `selected` and the read. It can when a loop or a comprehension reads
    /// again, and when the read waits in a lambda or a generator. Neither counts where the
    /// read stands in a part of it that a check for the same class lets run.
    fn python_runs_before(
        &self,
        selected: &PythonClassCheck,
        bound: u64,
        position: u64,
        work: &mut Work,
    ) -> bool {
        let end = position.saturating_add(1);
        let repeats = |range: ByteRange| {
            range.contains(bound)
                && !self.python_evaluated_outside(range, bound)
                && !self.python_evaluated_outside(range, position)
        };
        let loops = self.python_loops.containing(position, end);
        let expressions = self.python_expressions.containing(position, end);
        let around = loops
            .into_iter()
            .flatten()
            .filter(|range| !range.encloses(selected.name) && repeats(**range))
            .chain(
                expressions
                    .into_iter()
                    .flatten()
                    .filter(|range| repeats(**range) || self.python_waits(**range, position)),
            );
        for range in around {
            if !self.python_checks_again(selected, *range, position, work) {
                return true;
            }
        }
        false
    }

    /// Whether the read at `position` can wait in `expression` until later statements have
    /// run. A lambda can be called at any later time. A generator is read later as well,
    /// unless it is written as an argument, which the called function reads.
    fn python_waits(&self, expression: ByteRange, position: u64) -> bool {
        let Some(text) = self.text(expression) else {
            return true;
        };
        if self.python_evaluated_outside(expression, position) {
            return false;
        }
        text.starts_with(PythonKeyword::Lambda.as_str())
            || (text.starts_with('(')
                && !self.facts.calls().iter().any(|call| {
                    call.callee_range.end <= expression.start && call.range.encloses(expression)
                }))
    }

    /// Whether a check inside `range` lets the read at `position` run only for the name and
    /// class of `selected`.
    fn python_checks_again(
        &self,
        selected: &PythonClassCheck,
        range: ByteRange,
        position: u64,
        work: &mut Work,
    ) -> bool {
        let Some(asked) = self.text(selected.name).zip(self.text(selected.annotation)) else {
            return false;
        };
        self.python_checks_around(position).any(|check| {
            work.charge();
            range.encloses(check.name)
                && self.text(check.name).zip(self.text(check.annotation)) == Some(asked)
        })
    }

    /// The checks that hold at `position`, of every name.
    fn python_checks_around(&self, position: u64) -> impl Iterator<Item = &PythonClassCheck> {
        let end = position.saturating_add(1);
        let checks = self.python_class_checks.containing(position, end);
        checks.into_iter().flatten().copied()
    }

    /// Targets are written left to right, before the usual end of the statement. A
    /// binding inside a target expression (such as a walrus) ends inside it instead.
    fn python_earlier_target(&self, binding: &StaticBinding, position: u64) -> bool {
        binding.name.end <= position
            && position < binding.available_from
            && self
                .python_targets
                .resolve(binding.name.start, position.saturating_add(1))
                .is_some_and(|targets| targets.end < binding.available_from)
    }

    /// Whether the read at `position` stands in the value `binding` takes, or in the iterable
    /// of its loop. Python evaluates both before it binds the name.
    fn python_read_first(&self, binding: &StaticBinding, position: u64) -> bool {
        if self.python_earlier_target(binding, position) {
            return false;
        }
        binding.available_from > position
            || self.target_at(binding.name).is_some_and(|target| {
                // Only an assignment starts with the name it binds and holds a value.
                let assignment = target.symbol.item_range;
                assignment.start == binding.name.start && assignment.contains(position)
            })
    }

    /// Whether a name still holds at `position` what the `isinstance` check `selected` found.
    ///
    /// A binding between the two ends that when it binds the same variable. One in the scope
    /// of the read does. A comprehension, a lambda, a class body or an inner function binds a
    /// variable of its own, unless it declares the name `global` or `nonlocal`. The check
    /// itself is of a plain name, so a write to a member of its value rebinds nothing. A
    /// binding behind the check in its condition runs before the part that relies on it. One
    /// that takes effect behind the read counts where [`Self::python_runs_before`] finds it
    /// can run first.
    fn python_guard_available(
        &self,
        selected: &PythonClassCheck,
        position: u64,
        work: &mut Work,
    ) -> bool {
        let shadowed = self
            .by_name
            .get(PythonBuiltin::Isinstance.as_str())
            .into_iter()
            .flatten()
            .any(|binding| binding.scope.contains(selected.name.start));
        if shadowed {
            return false;
        }
        let owner = self
            .enclosing_callable(selected.name)
            .map(|target| target.symbol.name_range);
        let current = self
            .enclosing_callable(ByteRange {
                start: position,
                end: position.saturating_add(1),
            })
            .map(|target| target.symbol.name_range);
        if owner != current {
            return false;
        }
        let Some(name) = self.text(selected.name) else {
            return false;
        };
        for binding in self.by_name.get(name).into_iter().flatten() {
            work.charge();
            let bound = binding.name.start;
            let is_tested = selected.name.end <= bound && bound < selected.condition.end;
            if bound < selected.holds.start && !is_tested {
                continue;
            }
            let rebinds = match binding.kind {
                StaticBindingKind::PythonGlobal | StaticBindingKind::PythonNonlocal => {
                    self.python_same_variable(name, (binding.name, selected.name), work)
                }
                StaticBindingKind::PythonAnnotation { annotation }
                    if !self.python_annotated_value(binding, annotation) =>
                {
                    false
                }
                _ => {
                    binding.scope.contains(position)
                        && !self.python_evaluated_outside(binding.scope, position)
                }
            };
            let is_before =
                is_tested || (bound < position && !self.python_read_first(binding, position));
            if rebinds && (is_before || self.python_runs_before(selected, bound, position, work)) {
                return false;
            }
        }
        let Some(function) = self.enclosing_callable(selected.name) else {
            return true;
        };
        let scope = Scope {
            range: function.symbol.item_range,
            module: false,
        };
        let Some(end) = self.python_deletion_before(name, scope, position, work) else {
            return true;
        };
        // A check can narrow a new value after a deletion, but cannot bind the name.
        self.by_name.get(name).into_iter().flatten().any(|binding| {
            work.charge();
            Scope::of(self, binding) == scope
                && end <= binding.name.start
                && binding.name.end <= selected.name.start
                && match binding.kind {
                    StaticBindingKind::PythonAnnotation { annotation } => {
                        self.python_annotated_value(binding, annotation)
                    }
                    _ => true,
                }
        })
    }
}
