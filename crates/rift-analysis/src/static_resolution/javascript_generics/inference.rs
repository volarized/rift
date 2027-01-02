//! Class arguments proven from bare or construct signature parameters.

use super::{File, Index, Instance, ReferenceRole, Target, Work, js_binding};
use rift_syntax::{ByteRange, EcmaScriptSymbolKind, StaticCallee};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ArgumentInference {
    Function,
    Constructor,
}

impl File<'_> {
    /// Whether the call at `range` constructs its value with `new`.
    fn is_constructor_call(&self, range: ByteRange) -> bool {
        self.callbacks
            .calls
            .get(&range)
            .is_some_and(|call| call.callee == StaticCallee::Constructor)
    }
}

impl<'source> Index<'source> {
    pub(super) fn javascript_inferred_argument(
        &self,
        file: &File<'source>,
        call: ByteRange,
        callee: Target<'source>,
        parameter: ByteRange,
        inference: ArgumentInference,
        work: &mut Work,
    ) -> Option<Instance<'source>> {
        let declared = self.files.of(callee)?;
        let mut found: Option<Instance<'source>> = None;
        for (index, argument) in file.call_arguments(call)?.iter().enumerate() {
            let name = declared
                .callbacks
                .parameter(callee.symbol.name_range?, u32::try_from(index).ok()?)?;
            let constructor = declared.constructed_type(name);
            if inference == ArgumentInference::Constructor {
                let variable = declared.text(parameter)?;
                let written = declared
                    .javascript_written_type(name)
                    .and_then(|range| declared.text(range));
                if written.is_none_or(|text| {
                    !text
                        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '$'))
                        .any(|word| word == variable)
                }) {
                    continue;
                }
            }
            if inference == ArgumentInference::Constructor && constructor.is_some() {
                return None;
            }
            // Any other form of type, as `T[]`, can hold the type parameter too.
            let annotation =
                constructor.or_else(|| declared.declared_types.get(&name).copied().flatten())?;
            let binding = js_binding(
                declared,
                &self.javascript,
                declared.text(annotation)?,
                annotation.start,
                ReferenceRole::Type,
                work,
            );
            if binding.is_none_or(|binding| binding.name != parameter) {
                if constructor.is_some() || declared.type_arguments(annotation).is_some() {
                    return None;
                }
                continue;
            }
            let inferred_constructor = inference == ArgumentInference::Function
                && file.is_constructor_call(*argument)
                && self
                    .javascript_generic_receiver(file, *argument, work)
                    .flatten()
                    .is_none();
            if inferred_constructor {
                // Additional arguments and constraints require assignability inference.
                let single = file.call_arguments(call)?.len() == 1;
                let unconstrained = declared
                    .declared_types
                    .get(&parameter)
                    .is_none_or(Option::is_none);
                if !single || !unconstrained {
                    return None;
                }
            }
            let candidate = if constructor.is_some() {
                let class = self.javascript_target(file, *argument, ReferenceRole::Read, work)?;
                if !EcmaScriptSymbolKind::Class.matches(class.symbol.kind) {
                    return None;
                }
                Instance::new(class, Vec::new())
            } else {
                self.javascript_inference_value(file, *argument, work)?
            };
            let candidate = if inference == ArgumentInference::Constructor {
                self.javascript_constructor_constraint(declared, parameter, candidate, work)?
            } else {
                candidate
            };
            found = Some(match found {
                None => candidate,
                Some(previous) if inference == ArgumentInference::Constructor => {
                    (previous.arguments.is_empty()
                        && candidate.arguments.is_empty()
                        && super::super::javascript_members::is_same_type(
                            previous.class,
                            candidate.class,
                        ))
                    .then_some(previous)?
                }
                Some(previous) => self.javascript_competing_arguments(previous, candidate, work)?,
            });
        }
        found
    }

    pub(super) fn javascript_inferred_constructor(
        &self,
        file: &File<'source>,
        call: ByteRange,
        class: Target<'source>,
        work: &mut Work,
    ) -> Option<Instance<'source>> {
        use rift_syntax::EcmaScriptWellKnownName;
        let declared = self.files.of(class)?;
        let parameters = declared.type_parameters(class.symbol.name_range?)?;
        let constructor = self.javascript_class_member(
            class,
            EcmaScriptWellKnownName::Constructor.as_str(),
            super::MemberMode::Instance,
            ReferenceRole::Call,
            work,
        )?;
        // Inherited and overloaded constructors need signature selection and substitution.
        if constructor.file.path != class.file.path
            || constructor.symbol.container.as_deref() != Some(class.symbol.qualified_name.as_str())
            || declared.named(&constructor.symbol.qualified_name).count() != 1
        {
            return None;
        }
        let mut arguments = Vec::new();
        for parameter in parameters {
            let argument = self.javascript_inferred_argument(
                file,
                call,
                constructor,
                *parameter,
                ArgumentInference::Constructor,
                work,
            )?;
            if !argument.proven {
                return None;
            }
            arguments.push((
                (declared.document.path, *parameter),
                Some(std::sync::Arc::new(argument)),
            ));
        }
        Some(Instance::new(class, arguments))
    }

    fn javascript_constructor_constraint(
        &self,
        declared: &File<'source>,
        parameter: ByteRange,
        candidate: Instance<'source>,
        work: &mut Work,
    ) -> Option<Instance<'source>> {
        let Some(constraint) = declared.declared_types.get(&parameter).copied().flatten() else {
            return Some(candidate);
        };
        let bound = self.javascript_generic_type(declared, constraint, &[], false, work)?;
        if !bound.arguments.is_empty() || !candidate.arguments.is_empty() {
            return None;
        }
        let (line, open) = self.javascript_class_line(candidate.class, work);
        let (required, unknown) = self.javascript_class_line(bound.class, work);
        if open || unknown {
            return Some(bound);
        }
        self.javascript_satisfies_bound(&required, &line, work)?
            .then_some(candidate)
    }

    fn javascript_inference_value(
        &self,
        file: &File<'source>,
        argument: ByteRange,
        work: &mut Work,
    ) -> Option<Instance<'source>> {
        use super::super::javascript_members::is_same_type;
        let binding = js_binding(
            file,
            &self.javascript,
            file.text(argument)?,
            argument.start,
            ReferenceRole::Read,
            work,
        );
        if binding.is_some_and(|binding| file.javascript_binding_reassigned(binding)) {
            return None;
        }
        if let Some(receiver) = self
            .javascript_generic_receiver(file, argument, work)
            .flatten()
        {
            let actual = self.javascript_value_class(file, argument, None, work)?;
            return is_same_type(receiver.class, actual).then_some(receiver);
        }
        if file.is_constructor_call(argument) {
            let class = self.javascript_call_result(file, argument, work)?;
            let declared = self.files.of(class)?;
            // A generic constructor without written arguments needs its own inference.
            if declared.type_parameters(class.symbol.name_range?).is_some() {
                return None;
            }
            return Some(Instance::new(class, Vec::new()));
        }
        let written = file.declared_types.get(&binding?.name).copied().flatten()?;
        let receiver = self.javascript_generic_type(file, written, &[], false, work)?;
        if !receiver.arguments.is_empty() {
            return None;
        }
        let actual = self.javascript_value_class(file, argument, None, work)?;
        Some(Instance::new(actual, Vec::new()))
    }

    fn javascript_competing_arguments(
        &self,
        previous: Instance<'source>,
        candidate: Instance<'source>,
        work: &mut Work,
    ) -> Option<Instance<'source>> {
        use super::super::javascript_members::is_same_type;
        // Generic arguments may differ even where both instances share their class.
        if !previous.arguments.is_empty() || !candidate.arguments.is_empty() {
            return None;
        }
        if is_same_type(previous.class, candidate.class) {
            return Some(previous);
        }
        let (candidate_line, candidate_open) = self.javascript_class_line(candidate.class, work);
        if !candidate_open
            && candidate_line
                .iter()
                .any(|base| is_same_type(*base, previous.class))
        {
            return Some(previous);
        }
        let (previous_line, previous_open) = self.javascript_class_line(previous.class, work);
        if !previous_open
            && previous_line
                .iter()
                .any(|base| is_same_type(*base, candidate.class))
        {
            return Some(candidate);
        }
        None
    }
}
