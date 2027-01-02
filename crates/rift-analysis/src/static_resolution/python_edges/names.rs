//! Python names read and written as values.

use std::collections::BTreeMap;

use rift_core::ReferenceRole;
use rift_protocol::read::{EdgeKind, SymbolKind};
use rift_syntax::{ByteRange, PythonNodeKind, StaticBinding, StaticBindingKind, SyntaxSymbol};

use super::super::{
    ExternalOccurrence, File, Index, StaticOccurrence, StaticResolution, Target, Work,
};
use super::star_imports::StarName;
use super::{ModuleName, Scope, ScopeLookup, written_module};
use crate::analyzer::module::python::is_scoped_alias;

/// What one read or written name names.
#[derive(Clone)]
pub(super) enum Name<'source> {
    /// A name without a declaration that another scope can read: a local, a parameter, a
    /// comprehension name, a builtin.
    Local,
    /// A name of a module, a class or an import whose bindings name no one declaration.
    Refused,
    Declared(Target<'source>),
    /// A declaration of a dependency or the standard library.
    External(super::super::external::ExternalTarget),
}

impl Name<'_> {
    /// Whether both name one declaration.
    fn agrees(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Declared(left), Self::Declared(right)) => {
                left.file.path == right.file.path
                    && left.symbol.qualified_name == right.symbol.qualified_name
            }
            (Self::External(left), Self::External(right)) => left == right,
            _ => false,
        }
    }
}

/// The stack position of each unfinished import and the positions waiting
/// for star imports. A back edge selects the first such import in the cycle.
#[derive(Default)]
pub(super) struct OpenNames<'index> {
    positions: BTreeMap<ModuleName<'index>, usize>,
    stars: BTreeMap<usize, ModuleName<'index>>,
}
impl<'index> OpenNames<'index> {
    pub(super) fn contains(&self, name: ModuleName<'_>) -> bool {
        self.positions.contains_key(&name)
    }
    pub(super) fn push(&mut self, name: ModuleName<'index>) {
        self.positions.insert(name, self.positions.len());
    }
    fn pop(&mut self, name: ModuleName<'index>) {
        if let Some(position) = self.positions.remove(&name) {
            self.stars.remove(&position);
        }
    }
    pub(super) fn star(&mut self, name: ModuleName<'index>) {
        self.stars.insert(self.positions[&name], name);
    }
    pub(super) fn behind(&mut self, name: ModuleName<'_>) -> Option<ModuleName<'index>> {
        let first = *self.positions.get(&name)?;
        let position = *self.stars.range(first..).next()?.0;
        self.stars.remove(&position)
    }
}

enum Import<'index, 'source> {
    Visit(ModuleName<'index>),
    Close(ModuleName<'index>),
    Restore(ModuleName<'index>),
    Own(ModuleName<'index>),
    Answer(Name<'source>),
    Bindings(
        &'index File<'source>,
        std::vec::IntoIter<&'source StaticBinding>,
        Name<'source>,
        bool,
    ),
}

/// One earlier direct initialization whose scope has other bindings to verify.
pub(in crate::static_resolution) struct ReassignedLocalRead<'source> {
    read: ByteRange,
    target: Target<'source>,
    scope: Scope,
}

enum LocalReadScope {
    Single,
    Reassigned(Scope),
}

#[derive(Clone, Copy)]
pub(super) enum SupplementalLocalBinding {
    Loop,
    AssignmentExpression,
    LambdaParameter,
    ScopedAlias,
}

impl<'source> Index<'source> {
    /// Records direct function-local reads after all earlier reference work.
    pub(in crate::static_resolution) fn python_local_reads(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
        parameters: bool,
    ) -> Vec<ReassignedLocalRead<'source>> {
        let mut reassigned = Vec::new();
        for &(read, name) in file.facts.python_local_reads() {
            if file.python_loop_bindings.contains_key(&name)
                || file.python_lambda_parameters.contains_key(&name)
                || file.python_scoped_aliases.contains_key(&name)
                || file
                    .python_assignment_expression_bindings
                    .contains_key(&name)
            {
                continue;
            }
            let target = match file.python_parameters.get(&name) {
                Some(&Some(symbol))
                    if parameters
                        && !symbol.is_python_overload_parameter()
                        && !symbol.is_python_property_receiver() =>
                {
                    Some(Target {
                        file: file.document,
                        symbol,
                    })
                }
                None if !parameters => file.target_at(name),
                _ => continue,
            };
            work.charge();
            let Some(target) = target else {
                continue;
            };
            match file.python_local_read_scope(read, name, target, work) {
                Some(LocalReadScope::Single) => {
                    self.record_python_local_read(file, read, target, result);
                }
                Some(LocalReadScope::Reassigned(scope)) => {
                    reassigned.push(ReassignedLocalRead {
                        read,
                        target,
                        scope,
                    });
                }
                None => {}
            }
        }
        reassigned
    }

    /// Records reads of one local variable written by several assignments in its own scope.
    pub(in crate::static_resolution) fn python_reassigned_local_reads(
        &self,
        file: &File<'source>,
        reads: Vec<ReassignedLocalRead<'source>>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        for site in reads {
            work.charge();
            if file.proves_local_reassignment(&site) {
                self.record_python_local_read(file, site.read, site.target, result);
            }
        }
    }

    /// Records proved reads of an immediate outer function's initialized local.
    pub(in crate::static_resolution) fn python_captured_local_reads(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        for &(read, name) in file.facts.python_captured_local_reads() {
            work.charge();
            if let Some(target) = file.python_captured_local_target(read, name, work) {
                self.record_python_local_read(file, read, target, result);
            }
        }
    }

    /// Resolves direct receiver uses after the earlier function-local passes.
    pub(in crate::static_resolution) fn python_receiver_reads(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        for &(read, name) in file.facts.python_receiver_reads() {
            work.charge();
            if !file.is_python_property_receiver(name)
                && let Some(target) = file.python_receiver_read_target(read, name, work)
            {
                self.record_python_local_read(file, read, target, result);
            }
        }
    }

    /// Resolves the property receivers of `file` after the earlier work and edge stages.
    pub(super) fn python_property_receiver_reads(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        if !file.has_python_property_receiver {
            return;
        }
        for &(read, name) in file.facts.python_local_reads() {
            if file.python_loop_bindings.contains_key(&name)
                || file.python_lambda_parameters.contains_key(&name)
                || file.python_scoped_aliases.contains_key(&name)
                || file
                    .python_assignment_expression_bindings
                    .contains_key(&name)
            {
                continue;
            }
            work.charge();
            if file.is_python_property_receiver(name)
                && let Some(target) = file.python_parameter_read_target(read, name, work)
            {
                self.record_python_local_read(file, read, target, result);
            }
        }
        for &(read, name) in file.facts.python_receiver_reads() {
            work.charge();
            if file.is_python_property_receiver(name)
                && let Some(target) = file.python_receiver_read_target(read, name, work)
            {
                self.record_python_local_read(file, read, target, result);
            }
        }
    }

    /// Resolves direct variadic parameter reads after the earlier parameter passes.
    pub(in crate::static_resolution) fn python_variadic_reads(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        for &(read, name) in file.facts.python_variadic_reads() {
            work.charge();
            if let Some(target) = file
                .python_parameter_read_target(read, name, work)
                .filter(|target| target.symbol.is_python_variadic_parameter())
            {
                self.record_python_local_read(file, read, target, result);
            }
        }
    }

    /// Resolves a parameter read of the physical overload implementation.
    pub(in crate::static_resolution) fn python_overload_parameter_reads(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        for &(read, name) in file.facts.python_local_reads() {
            let Some(&Some(symbol)) = file.python_parameters.get(&name) else {
                continue;
            };
            if !symbol.is_python_overload_parameter() {
                continue;
            }
            work.charge();
            if file.enclosing_callable(read).is_some_and(|caller| {
                matches!(
                    caller.symbol.python_overload.as_deref(),
                    Some(
                        rift_syntax::PythonOverload::Ordinary
                            | rift_syntax::PythonOverload::GuardedImplementation
                    )
                )
            }) && let Some(target) = file.python_parameter_read_target(read, name, work)
            {
                self.record_python_local_read(file, read, target, result);
            }
        }
    }

    /// Resolves the scoped comprehension reads of `file` after established reference work.
    pub(super) fn python_comprehension_reads(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        if file.python_comprehension_bindings.is_empty() {
            return;
        }
        for &read in file.facts.python_comprehension_reads() {
            work.charge();
            if let Some(target) = file.python_comprehension_read_target(read, work) {
                result.record(self.python_access(file, read, ReferenceRole::Read, target));
            }
        }
    }

    /// Resolves the reads of one kind of local binding after all established edge work.
    pub(super) fn python_supplemental_local_reads(
        &self,
        file: &File<'source>,
        kind: SupplementalLocalBinding,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let bindings = match kind {
            SupplementalLocalBinding::Loop => &file.python_loop_bindings,
            SupplementalLocalBinding::AssignmentExpression => {
                &file.python_assignment_expression_bindings
            }
            SupplementalLocalBinding::LambdaParameter => &file.python_lambda_parameters,
            SupplementalLocalBinding::ScopedAlias => &file.python_scoped_aliases,
        };
        if bindings.is_empty() {
            return;
        }
        for &(read, name) in file.facts.python_local_reads() {
            let Some(&Some(symbol)) = bindings.get(&name) else {
                continue;
            };
            work.charge();
            let target = Target {
                file: file.document,
                symbol,
            };
            if matches!(kind, SupplementalLocalBinding::LambdaParameter) {
                if file.python_lambda_read_selects(read, name, work) {
                    result.record(self.python_access(file, read, ReferenceRole::Read, target));
                }
            } else if matches!(
                file.python_local_read_scope(read, name, target, work),
                Some(LocalReadScope::Single)
            ) {
                self.record_python_local_read(file, read, target, result);
            }
        }
    }

    fn record_python_local_read(
        &self,
        file: &File<'source>,
        read: ByteRange,
        target: Target<'source>,
        result: &mut StaticResolution,
    ) {
        if let Some(occurrence) = self
            .python_access(file, read, ReferenceRole::Read, target)
            .filter(|site| site.edge_from.is_some())
        {
            result.record(Some(occurrence));
        }
    }

    /// Records one read of a plain name.
    pub(super) fn python_name_read(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let occurrence = match self.python_shared_name(file, range, work) {
            Name::Local => return,
            Name::Refused => None,
            Name::Declared(target) => self.python_access(file, range, ReferenceRole::Read, target),
            Name::External(target) => {
                if let Some(external) = self.python_external_access(file, range, target) {
                    result.external.push(external);
                    return;
                }
                None
            }
        };
        result.record_unit_kind(file.document.placement.unit(), occurrence, EdgeKind::Reads);
    }

    /// The written root name of an already resolved path, when it names a module.
    pub(super) fn python_member_module_qualifier(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let Name::Declared(target) = self.python_shared_name(file, range, work) else {
            return None;
        };
        if !target.symbol.kinds.contains(&SymbolKind::Module) {
            return None;
        }
        self.python_access(file, range, ReferenceRole::Read, target)
    }

    /// Reads the independently resolved first name of an established value path.
    pub(super) fn python_value_qualifier(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        match self.python_shared_name(file, range, work) {
            Name::Declared(target) if target.symbol.kinds.contains(&SymbolKind::Module) => {
                if let Some(occurrence) =
                    self.python_access(file, range, ReferenceRole::Read, target)
                {
                    result.record(Some(occurrence));
                }
            }
            Name::Declared(target) if target.symbol.kinds.contains(&SymbolKind::Constructible) => {
                result
                    .deferred_python_class_qualifiers
                    .extend(self.python_access(file, range, ReferenceRole::Read, target));
            }
            Name::External(target) => {
                result
                    .deferred_python_import_qualifiers
                    .extend(self.python_external_access(file, range, target));
            }
            Name::Local | Name::Refused | Name::Declared(_) => {}
        }
    }

    /// Records one write of a name that the module or a class holds.
    pub(super) fn python_name_write(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let occurrence = match self.python_written_name(file, range, work) {
            Name::Local => return,
            Name::Declared(target) => self.python_access(file, range, ReferenceRole::Write, target),
            Name::Refused | Name::External(_) => None,
        };
        result.record_unit_kind(file.document.placement.unit(), occurrence, EdgeKind::Writes);
    }

    /// The declaration of the name that a module or class holds. An import declares nothing
    /// here, so a write that replaces it names no declaration.
    fn python_written_name(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Name<'source> {
        let Some(name) = file.text(range) else {
            return Name::Refused;
        };
        if file.blocked(range.start) {
            return Name::Refused;
        }
        let around = file.bindings_around(name, range).collect::<Vec<_>>();
        let scope = match file.python_scope(&around, range.start, work) {
            ScopeLookup::Found(selected) => Some(selected.scope),
            ScopeLookup::Missing => None,
            ScopeLookup::Blocked => return Name::Refused,
        };
        let held: Vec<_> = match scope.filter(|scope| !scope.module) {
            Some(scope) => around
                .into_iter()
                .filter(|binding| Scope::of(file, binding) == scope)
                .collect(),
            // A write replaces what a star import binds, like an import.
            None if !matches!(
                self.python_star(file, name, range.start, work),
                StarName::None
            ) =>
            {
                return Name::Refused;
            }
            None => file.python_held_bindings(name),
        };
        if held.iter().copied().any(imports) {
            return Name::Refused;
        }
        self.python_one_declaration(file, &held, work)
    }

    /// The declaration every binding of the read scope names.
    fn python_shared_name(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Name<'source> {
        let Some(name) = file.text(range) else {
            return Name::Refused;
        };
        let bindings = file.bindings_around(name, range).collect::<Vec<_>>();
        let selected = match file.python_scope(&bindings, range.start, work) {
            ScopeLookup::Found(selected) => selected,
            ScopeLookup::Missing => return self.python_module_name(file, name, range.start, work),
            ScopeLookup::Blocked => return Name::Refused,
        };
        let scope = selected.scope;
        let rebound = |work: &mut Work| {
            self.edge_python_name(file, range, work)
                .map_or(Name::Refused, Name::Declared)
        };
        let redirected = selected.redirected_deletion(file, name, range.start, work);
        if scope.module {
            if redirected.is_some() {
                return rebound(work);
            }
            return self.python_module_name(file, name, range.start, work);
        }
        let held = bindings
            .into_iter()
            .filter(|binding| Scope::of(file, binding) == scope)
            .collect::<Vec<_>>();
        let class = file.class_scopes.contains(&scope.range);
        if !class && !held.iter().any(|binding| shares(binding.kind)) {
            return Name::Local;
        }
        if redirected.is_some()
            || file
                .python_deletion_before(name, scope, range.start, work)
                .is_some()
        {
            return rebound(work);
        }
        // A parameter beside a declaration is a value of its own.
        let parameter = !class
            && held
                .iter()
                .any(|binding| !shares(binding.kind) && file.target_at(binding.name).is_none());
        if parameter || file.blocked(range.start) {
            return Name::Refused;
        }
        let ran = file.python_ran(held, scope, range.start, work);
        if !class {
            // The declaration has not run where the variables of its name alone have.
            return if ran.is_empty() {
                Name::Refused
            } else if ran.iter().any(|binding| shares(binding.kind)) {
                self.python_one_declaration(file, &ran, work)
            } else {
                Name::Local
            };
        }
        // A class body reads the module's name until it binds its own.
        let module = self.python_module_name(file, name, range.start, work);
        if ran.is_empty() {
            return module;
        }
        match module {
            Name::Local => self.python_one_declaration(file, &ran, work),
            // Nothing tells whether the class bound its own under a condition.
            Name::Refused | Name::Declared(_) | Name::External(_) => Name::Refused,
        }
    }

    /// The declaration a read at `position` of a name of the module names.
    fn python_module_name(
        &self,
        file: &File<'source>,
        name: &'source str,
        position: u64,
        work: &mut Work,
    ) -> Name<'source> {
        match self.python_star(file, name, position, work) {
            StarName::None => {}
            StarName::Module(module) => {
                let Some(selected) = self.python_export_file(module, name, work) else {
                    return Name::Refused;
                };
                let name = (selected.document.path.as_str(), name);
                return self.python_imports(Import::Visit(name), work);
            }
            StarName::Unknown => return Name::Refused,
        }
        let module = file.python_module_bindings(name);
        let global = file.python_globals.get(name).into_iter().flatten();
        let mut reached = global.copied().collect::<Vec<_>>();
        if module.is_empty() && reached.is_empty() {
            return Name::Local;
        }
        if file.blocked(position) {
            return Name::Refused;
        }
        if let Some(first) = module.first() {
            let scope = Scope::of(file, first);
            let ran = file.python_ran(module, scope, position, work);
            reached.splice(..0, ran);
        }
        if reached.is_empty() {
            return Name::Refused;
        }
        self.python_one_declaration(file, &reached, work)
    }

    pub(super) fn python_one_declaration(
        &self,
        file: &File<'source>,
        bindings: &[&'source StaticBinding],
        work: &mut Work,
    ) -> Name<'source> {
        self.python_imports(
            Import::Bindings(
                file,
                Vec::from(bindings).into_iter(),
                Name::Local,
                bindings.iter().copied().any(imports),
            ),
            work,
        )
    }

    /// Keep the remaining bindings and the agreed answer on the heap. Each
    /// child completes before its parent reads the next binding.
    fn python_imports<'index>(
        &'index self,
        start: Import<'index, 'source>,
        work: &mut Work,
    ) -> Name<'source> {
        let mut scratch = crate::resolution_budget::Scratch::new();
        let mut open = OpenNames::default();
        let mut ended = BTreeMap::<ModuleName<'index>, Name<'source>>::new();
        let mut stack = vec![start];
        let mut answer = Name::Local;
        while let Some(step) = stack.pop() {
            if scratch.ready().is_none() {
                return Name::Refused;
            }
            match step {
                Import::Answer(named) => answer = named,
                Import::Visit((path, name)) => {
                    let Some(at) = self.python.follow(path, name) else {
                        return Name::Refused;
                    };
                    if let Some(known) = ended.get(&at) {
                        answer = known.clone();
                        continue;
                    }
                    if open.contains(at) {
                        let Some(before) = open.behind(at) else {
                            return Name::Refused;
                        };
                        stack.push(Import::Restore(before));
                        stack.push(Import::Own(before));
                        continue;
                    }
                    if scratch
                        .reserve(
                            5 * size_of::<Import<'_, '_>>() + 8 * size_of::<ModuleName<'_>>(),
                            path,
                            name,
                        )
                        .is_none()
                    {
                        return Name::Refused;
                    }
                    open.push(at);
                    stack.push(Import::Close(at));
                    if self
                        .python_visit_import(at, &mut open, &mut stack, work)
                        .is_none()
                    {
                        return Name::Refused;
                    }
                }
                Import::Close(at) => {
                    open.pop(at);
                    if matches!(answer, Name::Local) {
                        return Name::Refused;
                    }
                    ended.insert(at, answer.clone());
                }
                Import::Restore(before) => {
                    open.star(before);
                    if matches!(answer, Name::Local) {
                        return Name::Refused;
                    }
                }
                Import::Own((path, name)) => {
                    answer = self.python_own_import((path, name), &mut stack, &mut scratch, work);
                    if matches!(answer, Name::Refused) {
                        return answer;
                    }
                }
                Import::Bindings(file, mut bindings, agreed, imported) => {
                    if matches!(answer, Name::Refused)
                        || !(matches!(agreed, Name::Local) || agreed.agrees(&answer))
                    {
                        return Name::Refused;
                    }
                    if let Some(binding) = bindings.next() {
                        work.charge();
                        let next = if imports(binding) {
                            if work.python_reads.waits() {
                                return Name::Refused;
                            }
                            self.python_imported_name(file, binding, work)
                        } else if let Some(target) = file.target_at(binding.name) {
                            Import::Answer(Name::Declared(target))
                        } else {
                            // A local without a declaration is harmless only in a
                            // group that contains no imports.
                            if imported {
                                return Name::Refused;
                            }
                            stack.push(Import::Bindings(file, bindings, agreed, false));
                            continue;
                        };
                        stack.push(Import::Bindings(file, bindings, answer, imported));
                        stack.push(next);
                        answer = Name::Local;
                    }
                }
            }
        }
        answer
    }

    fn python_own_import<'index>(
        &'index self,
        (path, name): ModuleName<'index>,
        stack: &mut Vec<Import<'index, 'source>>,
        scratch: &mut crate::resolution_budget::Scratch,
        work: &mut Work,
    ) -> Name<'source> {
        let Some(file) = self.files.names(path) else {
            return Name::Refused;
        };
        let bindings = file.python_held_bindings(name);
        if bindings.is_empty() {
            let Some(identity) = file
                .qualified_target(".")
                .and_then(super::super::Target::admitted_identity)
            else {
                return Name::Refused;
            };
            let Some(module) =
                super::importable_namespace(&identity.path()).map(|path| path.join("."))
            else {
                return Name::Refused;
            };
            return self
                .python_module_target(&format!("{module}.{name}"))
                .unwrap_or(Name::Refused);
        }
        if bindings.iter().copied().any(imports)
            && !self.python_module_slot_available(file, name, work)
        {
            return Name::Refused;
        }
        if scratch
            .reserve(std::mem::size_of_val(bindings.as_slice()), path, name)
            .is_none()
        {
            return Name::Refused;
        }

        let imported = bindings.iter().copied().any(imports);
        stack.push(Import::Bindings(
            file,
            bindings.into_iter(),
            Name::Local,
            imported,
        ));
        Name::Local
    }

    fn python_visit_import<'index>(
        &'index self,
        at: ModuleName<'index>,
        open: &mut OpenNames<'index>,
        stack: &mut Vec<Import<'index, 'source>>,
        work: &mut Work,
    ) -> Option<()> {
        let file = self.files.names(at.0)?;
        if let StarName::Module(starred) = self.python_star_passed_on(file, at.1, work) {
            if !self.python_module_slot_available(file, at.1, work) {
                return None;
            }
            open.star(at);
            let next = self.python_export_file(starred, at.1, work)?;
            stack.push(Import::Visit((next.document.path.as_str(), at.1)));
        } else {
            stack.push(Import::Own(at));
        }
        Some(())
    }

    /// What one import binds: the declaration its chain ends at.
    fn python_imported_name<'index>(
        &'index self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Import<'index, 'source> {
        let local = match binding.kind {
            StaticBindingKind::PythonImport {
                module,
                export: Some(export),
            } => (|| {
                let module = written_module(file, file.text(module)?)?;
                let exported = file.text(export)?;
                match self.python.module_path(&module) {
                    // A package importing a name from itself binds its submodule.
                    Some(path)
                        if !self.python.same_module(path, file.document.path.as_str())
                            || Some(exported) != file.text(binding.name) =>
                    {
                        let selected =
                            self.python_export_file(self.files.names(path)?, exported, work)?;
                        Some(Import::Visit((selected.document.path.as_str(), exported)))
                    }
                    _ => self
                        .python_module_target(&format!("{module}.{exported}"))
                        .map(Import::Answer),
                }
            })(),
            StaticBindingKind::PythonImport {
                module,
                export: None,
            } => file
                .text(module)
                .and_then(|module| written_module(file, module))
                .and_then(|module| self.python_module_target(&module))
                .map(Import::Answer),
            // Importing a dotted path binds its first component.
            StaticBindingKind::PythonModule { module } => file
                .text(module)
                .and_then(|module| self.python_module_target(module.split('.').next()?))
                .map(Import::Answer),
            _ => None,
        };
        local.unwrap_or_else(|| {
            Import::Answer(
                self.external_import(file, binding, work)
                    .map_or(Name::Refused, Name::External),
            )
        })
    }

    fn python_module_target(&self, module: &str) -> Option<Name<'source>> {
        let target = self.value_target(self.module_value(module)?)?;
        Some(Name::Declared(target))
    }

    /// An access of a declaration that a dependency or the standard library owns, from the
    /// same place as [`Self::python_access`].
    fn python_external_access(
        &self,
        file: &File<'source>,
        range: ByteRange,
        target: super::super::external::ExternalTarget,
    ) -> Option<ExternalOccurrence> {
        let mut external = Self::external_site(file, range, range, ReferenceRole::Read, target)?;
        external.edge_from = file
            .enclosing_callable(range)
            .and_then(|caller| self.python_identity(file, range, caller));
        Some(external)
    }
}

pub(super) fn imports(binding: &StaticBinding) -> bool {
    matches!(
        binding.kind,
        StaticBindingKind::PythonImport { .. } | StaticBindingKind::PythonModule { .. }
    )
}

fn physical_local_binding(binding: &StaticBinding) -> bool {
    !matches!(binding.kind, StaticBindingKind::PythonMemberWrite { .. })
}

/// Whether a binding of a function scope declares or imports what it names.
fn shares(kind: StaticBindingKind) -> bool {
    matches!(
        kind,
        StaticBindingKind::Local
            | StaticBindingKind::PythonFunction { .. }
            | StaticBindingKind::PythonImport { .. }
            | StaticBindingKind::PythonModule { .. }
    )
}

impl<'source> File<'source> {
    fn python_comprehension_read_target(
        &self,
        read: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let binding = self.checked_python_expression_read(read, work)?;
        Some(Target {
            file: self.document,
            symbol: self
                .python_comprehension_bindings
                .get(&binding.name)
                .copied()?,
        })
    }

    fn checked_python_expression_read(
        &self,
        read: ByteRange,
        work: &mut Work,
    ) -> Option<&'source StaticBinding> {
        if self.blocked(read.start) {
            return None;
        }
        let spelling = self.text(read)?;
        let (scope, bindings) = self.python_local_binding_scope(spelling, read, work)?;
        let mut bindings = bindings
            .into_iter()
            .filter(|binding| Scope::of(self, binding) == scope);
        let binding = bindings.next()?;
        (bindings.next().is_none() && binding.available_from <= read.start).then_some(binding)
    }

    fn python_lambda_read_selects(
        &self,
        read: ByteRange,
        name: ByteRange,
        work: &mut Work,
    ) -> bool {
        self.checked_python_expression_read(read, work)
            .is_some_and(|binding| binding.name == name)
    }

    fn is_python_property_receiver(&self, name: ByteRange) -> bool {
        self.has_python_property_receiver
            && self
                .python_parameters
                .get(&name)
                .is_some_and(|symbol| symbol.is_some_and(SyntaxSymbol::is_python_property_receiver))
    }

    fn python_receiver_read_target(
        &self,
        read: ByteRange,
        name: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let caller = self.enclosing_callable(read)?;
        let [receiver] = self
            .python_receivers
            .get(&caller.symbol.item_range)?
            .as_slice()
        else {
            return None;
        };
        if receiver.name != name {
            return None;
        }
        self.python_parameter_read_target(read, name, work)
    }

    fn python_parameter_read_target(
        &self,
        read: ByteRange,
        name: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let symbol = self.python_parameters.get(&name).copied().flatten()?;
        let target = Target {
            file: self.document,
            symbol,
        };
        matches!(
            self.python_local_read_scope(read, name, target, work),
            Some(LocalReadScope::Single)
        )
        .then_some(target)
    }

    /// The authored local initialization available to this read in its own function.
    fn python_local_read_scope(
        &self,
        read: ByteRange,
        name: ByteRange,
        target: Target<'source>,
        work: &mut Work,
    ) -> Option<LocalReadScope> {
        let caller = self.enclosing_callable(read)?;
        let body = caller.symbol.body_range?;
        let item = target.symbol.item_range;
        let in_scope = if target.symbol.is_python_parameter() {
            caller.symbol.item_range.encloses(item) && item.end <= body.start
        } else {
            (target.symbol.kind == "variable"
                || target.symbol.is_python_loop_binding()
                || target.symbol.is_python_assignment_expression_binding()
                || is_scoped_alias(target.symbol))
                && body.encloses(item)
        };
        if !in_scope
            || target.symbol.container.as_deref() != Some(caller.symbol.qualified_name.as_str())
            || !body.encloses(read)
            || item.end > read.start
            || !self.python_local_read_allowed(read)
        {
            return None;
        }
        let spelling = self.text(read)?;
        let (scope, bindings) = self.python_local_binding_scope(spelling, read, work)?;
        if scope.range != caller.symbol.item_range {
            return None;
        }
        let mut local = bindings
            .into_iter()
            .filter(|binding| Scope::of(self, binding) == scope);
        let binding = local.next()?;
        if binding.name != name || binding.available_from > read.start {
            return None;
        }
        if local.next().is_some() {
            return (!target.symbol.is_python_parameter())
                .then_some(LocalReadScope::Reassigned(scope));
        }
        (!self.local_deleted_before(spelling, scope, read.start)).then_some(LocalReadScope::Single)
    }

    fn python_captured_local_target(
        &self,
        read: ByteRange,
        name: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let caller = self.enclosing_callable(read)?;
        let outer = self.parent_callable(caller.symbol)?;
        let target = self.target_at(name)?;
        let outer_body = outer.symbol.body_range?;
        if !caller.symbol.body_range?.encloses(read)
            || !outer_body.encloses(caller.symbol.item_range)
            || !outer_body.encloses(target.symbol.item_range)
            || target.symbol.item_range.end > caller.symbol.item_range.start
            || target.symbol.container.as_deref() != Some(outer.symbol.qualified_name.as_str())
            || !self.python_local_read_allowed(read)
        {
            return None;
        }
        let spelling = self.text(read)?;
        let (scope, bindings) = self.python_local_binding_scope(spelling, read, work)?;
        if scope.range != outer.symbol.item_range
            || self.local_deleted_before(spelling, scope, scope.range.end)
        {
            return None;
        }
        let first = bindings
            .into_iter()
            .find(|binding| Scope::of(self, binding) == scope)?;
        (first.name == name
            && first.available_from <= caller.symbol.item_range.start
            && self.local_assignments_agree(scope, target))
        .then_some(target)
    }

    fn python_local_read_allowed(&self, read: ByteRange) -> bool {
        !self.in_python_annotation(read.start)
            && self
                .python_expressions
                .resolve(read.start, read.end)
                .is_none()
            && !self.blocked(read.start)
    }

    fn python_local_binding_scope(
        &self,
        spelling: &str,
        read: ByteRange,
        work: &mut Work,
    ) -> Option<(Scope, Vec<&'source StaticBinding>)> {
        let bindings = self
            .bindings_around(spelling, read)
            .filter(|binding| physical_local_binding(binding))
            .collect::<Vec<_>>();
        let ScopeLookup::Found(selected) = self.python_scope(&bindings, read.start, work) else {
            return None;
        };
        (!selected.scope.module && selected.redirected.is_none())
            .then_some((selected.scope, bindings))
    }

    fn local_deleted_before(&self, spelling: &str, scope: Scope, before: u64) -> bool {
        self.by_name.record(spelling);
        self.python_deletions
            .get(&(spelling, scope.range))
            .into_iter()
            .flatten()
            .any(|deletion| deletion.name.end <= before)
    }

    fn proves_local_reassignment(&self, site: &ReassignedLocalRead<'source>) -> bool {
        let spelling = site.target.symbol.name.as_str();
        !self.local_deleted_before(spelling, site.scope, site.read.start)
            && self.local_assignments_agree(site.scope, site.target)
    }

    fn local_assignments_agree(&self, scope: Scope, target: Target<'source>) -> bool {
        self.by_name
            .get(target.symbol.name.as_str())
            .into_iter()
            .flatten()
            .all(|binding| {
                if binding.kind == StaticBindingKind::PythonNonlocal
                    && scope.range.encloses(binding.scope)
                    && scope.range != binding.scope
                {
                    return false;
                }
                if !physical_local_binding(binding) || Scope::of(self, binding) != scope {
                    return true;
                }
                self.target_at(binding.name).is_some_and(|written| {
                    written.symbol.kind == "variable"
                        && written
                            .symbol
                            .syntax_element_kind
                            .is_some_and(|text| PythonNodeKind::Assignment.matches(text))
                        && written.symbol.qualified_name == target.symbol.qualified_name
                        && scope.range.encloses(written.symbol.item_range)
                })
            })
    }

    /// Every binding of a name.
    pub(super) fn python_bindings(
        &self,
        name: &str,
    ) -> impl Iterator<Item = &'source StaticBinding> {
        self.by_name.get(name).into_iter().flatten().copied()
    }

    /// The only binding of a name.
    pub(super) fn python_only_binding(&self, name: &str) -> Option<&'source StaticBinding> {
        let mut bindings = self.python_bindings(name);
        let binding = bindings.next()?;
        bindings.next().is_none().then_some(binding)
    }

    /// The bindings of a name in module statements.
    pub(super) fn python_module_bindings(&self, name: &str) -> Vec<&'source StaticBinding> {
        self.python_bindings(name)
            .filter(|binding| self.python_module_binding(binding))
            .collect()
    }

    /// The bindings of a name in module statements, then under `global`.
    pub(super) fn python_held_bindings(&self, name: &str) -> Vec<&'source StaticBinding> {
        let mut bindings = self.python_module_bindings(name);
        let global = self.python_globals.get(name).into_iter().flatten();
        bindings.extend(global.copied());
        bindings
    }

    /// The bindings of `scope` that can have run before a read at `position`.
    fn python_ran(
        &self,
        bindings: Vec<&'source StaticBinding>,
        scope: Scope,
        position: u64,
        work: &mut Work,
    ) -> Vec<&'source StaticBinding> {
        if !self.python_ordered(scope, position) {
            return bindings;
        }
        let mut ran = Vec::new();
        for binding in bindings {
            work.charge();
            let declared = self.target_at(binding.name);
            let end = declared.map_or(0, |target| target.symbol.item_range.end);
            let end = end.max(binding.available_from).max(binding.name.end);
            if end <= position || self.python_repeated(binding.name.start, scope, position) {
                ran.push(binding);
            }
        }
        ran
    }

    /// Whether the code at `position` runs in the order of the statements of `scope`: no
    /// function, lambda, comprehension or generator expression of the scope holds it, and no
    /// annotation, which can be evaluated later.
    pub(super) fn python_ordered(&self, scope: Scope, position: u64) -> bool {
        let end = position.saturating_add(1);
        let inside = |range: ByteRange| {
            scope.module || (scope.range != range && scope.range.encloses(range))
        };
        let runs = |callable: &SyntaxSymbol| {
            inside(callable.item_range)
                && callable
                    .body_range
                    .is_some_and(|body| body.contains(position))
        };
        let deferred = match self.callables_containing(position, end) {
            Some(mut around) => around.any(runs),
            None => self.callable_at(position, end).is_some_and(runs),
        };
        let mut expressions = self.python_expressions.containing(position, end);
        !deferred
            && !self.in_python_annotation(position)
            && !expressions.iter_mut().flatten().any(|expression| {
                inside(*expression) && !self.python_evaluated_outside(*expression, position)
            })
    }

    /// Whether a loop of `scope` holds both positions.
    fn python_repeated(&self, bound: u64, scope: Scope, position: u64) -> bool {
        let end = position.saturating_add(1);
        let mut loops = self.python_loops.containing(position, end);
        loops
            .iter_mut()
            .flatten()
            .any(|range| range.contains(bound) && (scope.module || scope.range.encloses(*range)))
    }
}
