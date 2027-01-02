//! Substitutions from written TypeScript type arguments.

use super::javascript::{MemberMode, js_binding};
use super::{File, Index, Target, Work};
use rift_core::ReferenceRole;
use rift_syntax::{ByteRange, StaticBindingKind, StaticCallee, StaticListKind, StaticValueKind};
use std::sync::Arc;

mod inference;
mod receivers;

type Substitution<'source> = (
    (&'source rift_core::ProjectPath, ByteRange),
    Option<Arc<Instance<'source>>>,
);

#[derive(Clone)]
pub(super) struct Instance<'source> {
    pub(super) class: Target<'source>,
    arguments: Vec<Substitution<'source>>,
    proven: bool,
    unresolved_constructor: bool,
}

// A type argument can itself be the result of a project-sized alias chain.
impl Drop for Instance<'_> {
    fn drop(&mut self) {
        let mut pending = std::mem::take(&mut self.arguments);
        while let Some((_, argument)) = pending.pop() {
            if let Some(mut child) = argument.and_then(Arc::into_inner) {
                pending.append(&mut child.arguments);
            }
        }
    }
}

struct TypeRead<'index, 'source> {
    file: &'index File<'source>,
    annotation: ByteRange,
    inherited: Arc<[Substitution<'source>]>,
    bounds: bool,
}

impl TypeRead<'_, '_> {
    /// An explicit argument inherits the substitutions of the use site.
    fn written_argument(&self, position: usize) -> Option<Self> {
        let annotation = *self.file.type_arguments(self.annotation)?.get(position)?;
        Some(Self {
            file: self.file,
            annotation,
            inherited: Arc::clone(&self.inherited),
            bounds: self.bounds,
        })
    }
}

enum TypeStep<'index, 'source> {
    Read(TypeRead<'index, 'source>),
    End((usize, ByteRange)),
    Parameters(
        TypeRead<'index, 'source>,
        Target<'source>,
        Vec<Substitution<'source>>,
        bool,
    ),
}

impl<'source> Instance<'source> {
    fn new(class: Target<'source>, arguments: Vec<Substitution<'source>>) -> Self {
        let proven = arguments
            .iter()
            .all(|(_, argument)| argument.as_ref().is_some_and(|argument| argument.proven));
        Self {
            class,
            arguments,
            proven,
            unresolved_constructor: false,
        }
    }
}

impl<'source> File<'source> {
    /// The type arguments written behind the name of a type, or the written default of a
    /// type parameter by its name.
    pub(super) fn type_arguments(&self, name: ByteRange) -> Option<&'source [ByteRange]> {
        self.facts.written_list(name, StaticListKind::TypeArguments)
    }

    /// The names of the type parameters of the declaration `name`.
    fn type_parameters(&self, name: ByteRange) -> Option<&'source [ByteRange]> {
        self.facts
            .written_list(name, StaticListKind::TypeParameters)
    }

    /// The type arguments that a call writes behind its callee.
    fn called_type_arguments(&self, callee: ByteRange) -> Option<&'source [ByteRange]> {
        self.facts
            .written_list(callee, StaticListKind::CalledTypeArguments)
    }

    /// The value arguments of a call.
    fn call_arguments(&self, call: ByteRange) -> Option<&'source [ByteRange]> {
        self.facts.written_list(call, StaticListKind::CallArguments)
    }

    fn is_empty_call(&self, call: ByteRange) -> bool {
        self.call_arguments(call).is_some_and(<[_]>::is_empty)
    }

    /// The type that the written construct signature of the parameter `name` gives.
    fn constructed_type(&self, name: ByteRange) -> Option<ByteRange> {
        let types = self
            .facts
            .written_list(name, StaticListKind::ConstructedType);
        types?.first().copied()
    }
}

impl<'source> Index<'source> {
    /// A generic receiver has its written arguments even through optional access.
    /// `Some(None)` is a substitution whose argument is not established, so a call on it
    /// must not be attributed to the constructor parameter’s constraint.
    #[allow(clippy::option_option)]
    pub(super) fn javascript_generic_chain(
        &self,
        file: &File<'source>,
        range: ByteRange,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<Option<Target<'source>>> {
        let chain = file.javascript_member_chain(range, work)?;
        if let Some(binding) = js_binding(
            file,
            &self.javascript,
            file.text(chain.root)?.trim(),
            chain.root.start,
            ReferenceRole::Read,
            work,
        ) && file.javascript_member_written(binding, chain.names.first()?)
        {
            return None;
        }
        let mut receiver = self.javascript_generic_receiver(file, chain.root, work)??;
        let unresolved = receiver.unresolved_constructor;
        let target = (|| {
            let (last, members) = chain.names.split_last()?;
            for (position, name) in members.iter().enumerate() {
                if self
                    .javascript_member_written_type(receiver.class, name, work)
                    .is_none()
                {
                    return self.javascript_class_member(
                        receiver.class,
                        &chain.names[position..].join("."),
                        MemberMode::Instance,
                        role,
                        work,
                    );
                }
                receiver = self.javascript_generic_field(&receiver, name, work)?;
            }
            self.javascript_class_member(receiver.class, last, MemberMode::Instance, role, work)
        })();
        (unresolved || target.is_some()).then_some(target)
    }

    pub(super) fn javascript_generic_type(
        &self,
        file: &File<'source>,
        annotation: ByteRange,
        inherited: &[Substitution<'source>],
        bounds: bool,
        work: &mut Work,
    ) -> Option<Instance<'source>> {
        work.javascript_lookup(file, annotation, |work| {
            let mut active = std::collections::BTreeSet::new();
            let mut scratch = crate::resolution_budget::Scratch::new();
            scratch.at(std::mem::size_of_val(inherited), file, annotation)?;
            let mut pending = vec![TypeStep::Read(TypeRead {
                file,
                annotation,
                inherited: inherited.into(),
                bounds,
            })];
            let mut answer = None;
            while let Some(step) = pending.pop() {
                scratch.ready()?;
                match step {
                    TypeStep::End(key) => {
                        active.remove(&key);
                    }
                    TypeStep::Read(read) => {
                        answer = None;
                        let file = read.file;
                        let at = read.annotation;
                        let key = (file.document.path.as_str().as_ptr() as usize, at);
                        scratch.at(5 * size_of::<TypeStep<'_, '_>>(), file, at)?;
                        if !active.insert(key) {
                            continue;
                        }
                        pending.push(TypeStep::End(key));
                        answer = self.read_type_step(read, &mut pending, work);
                    }
                    TypeStep::Parameters(read, named, mut arguments, returning) => {
                        let Some(declared) = self.files.of(named) else {
                            answer = None;
                            continue;
                        };
                        let Some(name) = named.symbol.name_range else {
                            answer = None;
                            continue;
                        };
                        let parameters = declared.type_parameters(name).unwrap_or_default();
                        if returning {
                            let parameter = parameters[arguments.len()];
                            arguments.push((
                                (declared.document.path, parameter),
                                answer.take().map(Arc::new),
                            ));
                        }
                        if let Some(parameter) = parameters.get(arguments.len()) {
                            work.charge();
                            scratch.at(
                                size_of::<Instance<'_>>() + 2 * size_of::<Substitution<'_>>(),
                                read.file,
                                read.annotation,
                            )?;
                            let child =
                                if let Some(argument) = read.written_argument(arguments.len()) {
                                    Some(argument)
                                } else if let Some(&annotation) =
                                    declared.type_arguments(*parameter).and_then(<[_]>::first)
                                {
                                    scratch.at(
                                        std::mem::size_of_val(arguments.as_slice()),
                                        declared,
                                        *parameter,
                                    )?;
                                    Some(TypeRead {
                                        file: declared,
                                        annotation,
                                        inherited: arguments.as_slice().into(),
                                        bounds: false,
                                    })
                                } else {
                                    None
                                };
                            pending.push(TypeStep::Parameters(read, named, arguments, true));
                            if let Some(next) = child {
                                pending.push(TypeStep::Read(next));
                            }
                        } else if rift_syntax::EcmaScriptSymbolKind::TypeAlias
                            .matches(named.symbol.kind)
                            && let Some(annotation) =
                                declared.declared_types.get(&name).copied().flatten()
                        {
                            pending.push(TypeStep::Read(TypeRead {
                                file: declared,
                                annotation,
                                inherited: arguments.into(),
                                bounds: false,
                            }));
                        } else {
                            answer = Some(Instance::new(named, arguments));
                        }
                    }
                }
            }
            answer
        })
    }

    fn read_type_step<'index>(
        &'index self,
        read: TypeRead<'index, 'source>,
        pending: &mut Vec<TypeStep<'index, 'source>>,
        work: &mut Work,
    ) -> Option<Instance<'source>> {
        let file = read.file;
        let at = read.annotation;
        let text = file.text(at)?;
        let binding = js_binding(
            file,
            &self.javascript,
            text.trim(),
            at.start,
            ReferenceRole::Type,
            work,
        );
        if let Some(binding) = binding.filter(|b| b.kind == StaticBindingKind::Shadow) {
            if let Some((_, argument)) = read
                .inherited
                .iter()
                .find(|((path, name), _)| *path == file.document.path && *name == binding.name)
            {
                return argument.as_deref().cloned();
            } else if read.bounds
                && let Some(annotation) = file.declared_types.get(&binding.name).copied().flatten()
            {
                pending.push(TypeStep::Read(TypeRead { annotation, ..read }));
            }
        } else if let Some(named) = self.javascript_target(file, at, ReferenceRole::Type, work) {
            pending.push(TypeStep::Parameters(read, named, Vec::new(), false));
        }
        None
    }

    pub(super) fn javascript_generic_field(
        &self,
        receiver: &Instance<'source>,
        name: &str,
        work: &mut Work,
    ) -> Option<Instance<'source>> {
        let member = self.javascript_class_member(
            receiver.class,
            name,
            MemberMode::Instance,
            ReferenceRole::Read,
            work,
        )?;
        let receiver = self.javascript_generic_declaring(receiver, member, work)?;
        let file = self.files.of(member)?;
        let annotation = file
            .declared_types
            .get(&member.symbol.name_range?)
            .copied()
            .flatten()?;
        self.javascript_generic_type(file, annotation, &receiver.arguments, false, work)
    }
}

impl<'source> Index<'source> {
    #[allow(clippy::option_option)]
    pub(super) fn javascript_generic_receiver(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Option<Instance<'source>>> {
        let mut members = Vec::new();
        let mut result = work.javascript_chain(file, range, |work, range, next| {
            if let Some(value) = file.javascript_values().get(&range)
                && value.kind == StaticValueKind::Index
                && let Some(element) = self.javascript_generic_element(file, value.value, work)
            {
                return Some(element.map(|class| Instance::new(class, Vec::new())));
            }
            if let Some(value) = file.javascript_values().get(&range)
                && value.kind == StaticValueKind::Assertion
            {
                return Some(self.javascript_generic_type(file, value.value, &[], true, work));
            }
            if let Some(value) = file.javascript_values().get(&range)
                && matches!(
                    value.kind,
                    StaticValueKind::Parenthesized
                        | StaticValueKind::NonNull
                        | StaticValueKind::Satisfies
                )
            {
                *next = Some(value.value);
                return None;
            }
            if file.callbacks.is_call(range) {
                return self.javascript_generic_call(file, range, work);
            }
            if let Some(member) = file.members.get(&range).copied().flatten() {
                members.push(member.member);
                *next = Some(member.receiver);
                return None;
            }
            let binding = js_binding(
                file,
                &self.javascript,
                file.text(range)?.trim(),
                range.start,
                ReferenceRole::Read,
                work,
            )?;
            if matches!(binding.kind, StaticBindingKind::JavaScriptImport { .. }) {
                let target = self.javascript_target(file, range, ReferenceRole::Read, work)?;
                let declared = self.files.of(target)?;
                let name = target.symbol.name_range?;
                let value = Self::javascript_alias_initializer(target)?;
                if !declared.takes_type_of(name, value)
                    || declared
                        .assignments
                        .name_writes
                        .contains_key(target.symbol.name.as_str())
                {
                    return None;
                }
                return self.javascript_generic_receiver(declared, value, work);
            }
            if let Some(annotation) = file.declared_types.get(&binding.name).copied().flatten() {
                let receiver = self.javascript_generic_type(file, annotation, &[], true, work)?;
                if file.type_arguments(annotation).is_none()
                    && !self.javascript_generic_heritage(receiver.class, work)
                {
                    return None;
                }
                return Some(Some(receiver));
            }
            if file.javascript_binding_reassigned(binding) {
                return None;
            }
            let value = file
                .callbacks
                .bound_call(binding.name)
                .or_else(|| Self::javascript_alias_initializer(file.target_at(binding.name)?))?;
            if !file.takes_type_of(binding.name, value) {
                return None;
            }
            *next = Some(value);
            None
        })?;
        for member in members.into_iter().rev() {
            result = result.and_then(|receiver| {
                self.javascript_generic_field(&receiver, file.text(member?)?, work)
            });
        }
        Some(result)
    }

    #[allow(clippy::option_option)]
    pub(super) fn javascript_generic_call(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Option<Instance<'source>>> {
        work.javascript_lookup(file, range, |work| {
            let call = file.callbacks.calls.get(&range)?;
            let callee = self.javascript_call(file, call, work)?;
            let declared = self.files.of(callee)?;
            let name = callee.symbol.name_range?;
            let parameters = declared.type_parameters(name);
            let written = file.called_type_arguments(call.callee_range);
            let annotation = if call.callee == StaticCallee::Constructor {
                if written.is_none() {
                    let parameters = parameters?;
                    let instance = self
                        .javascript_inferred_constructor(file, range, callee, work)
                        .unwrap_or_else(|| {
                            // The class and its ordinary members are still known. Only a
                            // use that needs a missing substitution has no target.
                            let arguments = parameters
                                .iter()
                                .map(|&name| ((declared.document.path, name), None))
                                .collect();
                            let mut instance = Instance::new(callee, arguments);
                            instance.unresolved_constructor = true;
                            instance
                        });
                    return Some(Some(instance));
                }
                return Some(self.javascript_generic_constructor(
                    file,
                    callee,
                    call.callee_range,
                    work,
                ));
            } else {
                let entries = declared.callbacks.returns.get(&name)?.as_ref()?;
                let [(None, annotation)] = entries.as_slice() else {
                    return None;
                };
                *annotation
            };
            // A plain method on a class without parameters has nothing to substitute.
            // Following the receiver here would visit the preceding calls again.
            if parameters.is_none()
                && declared.type_arguments(annotation).is_none()
                && let Some(container) = callee.symbol.container.as_deref()
            {
                let mut owners = declared.named(container);
                if owners.len() == 1
                    && let Some(name) = owners.next()?.name_range
                    && declared.type_parameters(name).is_none()
                {
                    return None;
                }
            }
            let arguments = self.javascript_generic_arguments(file, range, callee, work)?;
            if parameters.is_none()
                && declared.type_arguments(annotation).is_none()
                && arguments.is_empty()
            {
                return None;
            }
            let result =
                self.javascript_generic_type(declared, annotation, &arguments, false, work);
            if written.is_none() && result.as_ref().is_none_or(|result| !result.proven) {
                return None;
            }
            Some(result)
        })
    }

    fn javascript_generic_arguments(
        &self,
        file: &File<'source>,
        range: ByteRange,
        callee: Target<'source>,
        work: &mut Work,
    ) -> Option<Vec<Substitution<'source>>> {
        let call = file.callbacks.calls.get(&range)?;
        let declared = self.files.of(callee)?;
        let parameters = declared.type_parameters(callee.symbol.name_range?);
        let written = file.called_type_arguments(call.callee_range);
        // Only a generic owner can supply substitutions. Resolving the receiver
        // of a concrete method here would walk back through every preceding call,
        // even when the lookup already knows the method and its result type.
        let generic_owner = || {
            callee
                .symbol
                .container
                .as_deref()
                .and_then(|owner| declared.qualified_target(owner))
                .and_then(|owner| owner.symbol.name_range)
                .is_none_or(|name| declared.type_parameters(name).is_some())
        };
        let mut arguments = match call.callee {
            StaticCallee::Member { receiver, .. } if generic_owner() => self
                .javascript_generic_receiver(file, receiver, work)
                .flatten()
                .and_then(|receiver| self.javascript_generic_declaring(&receiver, callee, work))
                .map_or_else(Vec::new, |mut receiver| {
                    std::mem::take(&mut receiver.arguments)
                }),
            _ => Vec::new(),
        };
        for (parameter, argument) in parameters
            .unwrap_or_default()
            .iter()
            .zip(written.unwrap_or_default().iter())
        {
            arguments.push((
                (declared.document.path, *parameter),
                self.javascript_generic_type(file, *argument, &[], true, work)
                    .map(Arc::new),
            ));
        }
        if written.is_none() && file.is_empty_call(range) {
            for parameter in parameters.unwrap_or_default() {
                let defaults = declared.type_arguments(*parameter)?;
                let default = match defaults {
                    [] => declared.declared_types.get(parameter).copied().flatten(),
                    [default] => Some(*default),
                    _ => None,
                };
                let argument = default
                    .and_then(|default| {
                        self.javascript_generic_type(declared, default, &arguments, true, work)
                    })
                    .map(Arc::new);
                arguments.push(((declared.document.path, *parameter), argument));
            }
        }
        if written.is_none() && !file.is_empty_call(range) {
            for parameter in parameters.unwrap_or_default() {
                let argument = self
                    .javascript_inferred_argument(
                        file,
                        range,
                        callee,
                        *parameter,
                        inference::ArgumentInference::Function,
                        work,
                    )
                    .map(Arc::new);
                arguments.push(((declared.document.path, *parameter), argument));
            }
        }
        Some(arguments)
    }

    fn javascript_generic_constructor(
        &self,
        file: &File<'source>,
        class: Target<'source>,
        callee: ByteRange,
        work: &mut Work,
    ) -> Option<Instance<'source>> {
        let declared = self.files.of(class)?;
        let parameters = declared.type_parameters(class.symbol.name_range?)?;
        let arguments = parameters
            .iter()
            .zip(file.called_type_arguments(callee)?.iter())
            .map(|(parameter, argument)| {
                (
                    (declared.document.path, *parameter),
                    self.javascript_generic_type(file, *argument, &[], true, work)
                        .map(Arc::new),
                )
            })
            .collect();
        Some(Instance::new(class, arguments))
    }

    #[allow(clippy::option_option)]
    pub(super) fn javascript_generic_element(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Option<Target<'source>>> {
        let mut range = range;
        let mut seen = std::collections::BTreeSet::new();
        let mut scratch = crate::resolution_budget::Scratch::new();
        while !file.callbacks.calls.contains_key(&range) {
            scratch.at(3 * size_of::<ByteRange>(), file, range)?;
            if !seen.insert(range) {
                return None;
            }
            if let Some(binding) = js_binding(
                file,
                &self.javascript,
                file.text(range)?,
                range.start,
                ReferenceRole::Read,
                work,
            ) && let Some(call) = file.callbacks.bound_call(binding.name)
                && file.takes_type_of(binding.name, call)
            {
                range = call;
            } else {
                break;
            }
        }
        if let Some(call) = file.callbacks.calls.get(&range) {
            let callee = self.javascript_call(file, call, work).or_else(|| {
                // A local ambient function has a written return type but no
                // runtime binding. Only a single, unshadowed signature types the call.
                let name = file.text(call.callee_range)?;
                if call.callee != StaticCallee::Direct
                    || file.blocked(range.start)
                    || file.by_name.get(name).is_some_and(|bindings| {
                        bindings
                            .iter()
                            .any(|binding| binding.scope.contains(range.start))
                    })
                    || file.assignments.name_writes.contains_key(name)
                {
                    return None;
                }
                let mut signatures = file.named(name);
                if signatures.len() != 1 {
                    return None;
                }
                let signature = Target {
                    file: file.document,
                    symbol: signatures.next()?,
                };
                (signature.symbol.syntax_element_kind
                    == Some(rift_syntax::EcmaScriptNodeKind::FunctionSignature.as_str()))
                .then_some(signature)
            })?;
            let declared = self.files.of(callee)?;
            let element = declared
                .callbacks
                .element_returns
                .get(&callee.symbol.name_range?)
                .copied()
                .flatten()?;
            let arguments = self.javascript_generic_arguments(file, range, callee, work)?;
            let result = self.javascript_generic_type(declared, element, &arguments, false, work);
            if file.called_type_arguments(call.callee_range).is_none()
                && result.as_ref().is_none_or(|result| !result.proven)
            {
                return None;
            }
            return Some(result.map(|instance| instance.class));
        }
        let member = file.members.get(&range).copied().flatten()?;
        let receiver = self.javascript_generic_receiver(file, member.receiver, work)?;
        Some((|| {
            let receiver = receiver?;
            let field = self.javascript_class_member(
                receiver.class,
                file.text(member.member?)?,
                MemberMode::Instance,
                ReferenceRole::Read,
                work,
            )?;
            let receiver = self.javascript_generic_declaring(&receiver, field, work)?;
            let declared = self.files.of(field)?;
            let element = declared
                .element_types
                .get(&field.symbol.name_range?)
                .copied()
                .flatten()?;
            Some(
                self.javascript_generic_type(declared, element, &receiver.arguments, false, work)?
                    .class,
            )
        })())
    }
}
