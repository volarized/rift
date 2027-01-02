//! Integer proofs asked only when an index needs the element of a sequence.

use rift_syntax::{
    ByteRange, PythonBuiltin, PythonModule, PythonOperationKind, StaticBinding, StaticBindingKind,
};

use super::super::{File, Index, Work};
use super::annotations::{annotation_text, slice_range};
use super::elements::{Type, call_arguments, call_at, call_of, single_argument};
use super::lookups::Step;
use super::star_imports::StarName;
use super::{BindingOrder, Read, Scope, ScopeLookup, Value, binding_order};

impl<'source> Index<'source> {
    /// Every link is a cached step, including names with several possible assignments.
    pub(super) fn python_integer(
        &self,
        file: &File<'source>,
        value: ByteRange,
        work: &mut Work,
    ) -> bool {
        matches!(
            self.python_step(file, Step::Integer(value), work),
            Some(Value::NoClass)
        )
    }

    /// A proved integer has no class declared by these sources. A failed proof is unknown.
    pub(super) fn python_integer_value(
        &self,
        file: &File<'source>,
        value: ByteRange,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        let proved = if let Some(operation) = file.python_operation_at(value) {
            match operation.kind {
                PythonOperationKind::Number {
                    first,
                    second,
                    integer,
                } => {
                    integer
                        && first.is_none_or(|part| self.python_integer(file, part, work))
                        && second.is_none_or(|part| self.python_integer(file, part, work))
                }
                PythonOperationKind::Same { operand } => self.python_integer(file, operand, work),
                PythonOperationKind::Either { first, second } => {
                    self.python_integer(file, first, work)
                        && self.python_integer(file, second, work)
                }
                _ => false,
            }
        } else if let Some(call) = call_at(file, value) {
            self.python_integer_builtin(file, call.callee_range, work) == Some(PythonBuiltin::Len)
                && single_argument(file, call, work).is_some()
        } else if file.text(value)?.contains('.') {
            matches!(self.python_value_type(file, value, work), Some(Type::Written(source, annotation))
                if self.python_integer_annotation(source, annotation, work))
        } else {
            self.python_integer_name(file, value, work)
        };
        proved.then_some(Value::NoClass)
    }

    /// This proof never selects a binding for an ordinary read.
    fn python_integer_name(&self, file: &File<'source>, value: ByteRange, work: &mut Work) -> bool {
        let Some(name) = file.text(value) else {
            return false;
        };
        if file.blocked(value.start) {
            return false;
        }
        let bindings = file.bindings_around(name, value).collect::<Vec<_>>();
        let ScopeLookup::Found(selected) = file.python_scope(&bindings, value.start, work) else {
            return false;
        };
        if selected.rebound
            || file
                .python_deletion_before(name, selected.scope, value.start, work)
                .is_some()
            || Self::python_integer_redirected_write(file, name, selected.scope, work)
        {
            return false;
        }
        if selected.scope.module
            && (self.python_unchanged_module_binding(file, name).is_none()
                || !matches!(
                    self.python_star(file, name, value.start, work),
                    StarName::None
                ))
        {
            return false;
        }
        let later = match binding_order(file, &bindings, selected.scope, value.start, work) {
            BindingOrder::EarlierTarget(binding) => {
                return self.python_integer_binding(file, binding, work);
            }
            BindingOrder::Later(later) => later,
        };
        let mut found = false;
        for binding in bindings {
            work.charge();
            if Scope::of(file, binding) != selected.scope || later.contains(&binding.name.start) {
                continue;
            }
            found = true;
            if !self.python_integer_binding(file, binding, work) {
                return false;
            }
        }
        found
    }

    /// A nested write through nonlocal changes the same enclosing binding.
    fn python_integer_redirected_write(
        file: &File<'source>,
        name: &str,
        scope: Scope,
        work: &mut Work,
    ) -> bool {
        let Some(bindings) = file.by_name.get(name) else {
            return false;
        };
        bindings.iter().any(|binding| {
            work.charge();
            matches!(binding.kind, StaticBindingKind::PythonNonlocal)
                && matches!(file.python_scope(bindings, binding.name.start, work),
                    ScopeLookup::Found(selected) if selected.rebound && selected.scope == scope)
        })
    }

    fn python_integer_binding(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> bool {
        let (file, binding) = if let StaticBindingKind::PythonImport {
            export: Some(_), ..
        } = binding.kind
        {
            let Some((path, name)) = file
                .text(binding.name)
                .and_then(|name| self.python.follow(file.document.path.as_str(), name))
            else {
                return false;
            };
            let Some(source) = self.files.names(path) else {
                return false;
            };
            let Some(next) = self.python_unchanged_module_binding(source, name) else {
                return false;
            };
            // follow exhausts the import chain. A terminal import is unresolved.
            if matches!(next.kind, StaticBindingKind::PythonImport { .. })
                || !matches!(self.python_star_export(source, name, work), StarName::None)
            {
                return false;
            }
            (source, next)
        } else {
            (file, binding)
        };
        match binding.kind {
            StaticBindingKind::PythonAnnotation { annotation } => {
                self.python_integer_annotation(file, annotation, work)
            }
            StaticBindingKind::PythonAlias { value } => self.python_integer(file, value, work),
            StaticBindingKind::PythonInstance { constructor } => call_of(file, constructor)
                .is_some_and(|call| self.python_integer(file, call.range, work)),
            StaticBindingKind::PythonElement { iterable, position } => {
                let Some(call) = call_at(file, iterable) else {
                    return false;
                };
                let Some(arguments) = call_arguments(file, call, work) else {
                    return false;
                };
                match self.python_integer_builtin(file, call.callee_range, work) {
                    Some(PythonBuiltin::Range) => {
                        position.is_none() && (1..=3).contains(&arguments.len())
                    }
                    Some(PythonBuiltin::Enumerate) => {
                        position.is_some_and(|part| part.index == 0 && part.count == 2)
                            && (1..=2).contains(&arguments.len())
                            && arguments.iter().all(|argument| {
                                file.text(*argument).is_some_and(|text| {
                                    !text.starts_with(rift_syntax::PythonKeyword::Star.as_str())
                                })
                            })
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn python_integer_annotation(
        &self,
        file: &File<'source>,
        annotation: ByteRange,
        work: &mut Work,
    ) -> bool {
        let Some(written) = file.text(annotation) else {
            return false;
        };
        let Some(annotation) = slice_range(annotation, written, annotation_text(written)) else {
            return false;
        };
        self.python_integer_builtin(file, annotation, work) == Some(PythonBuiltin::Int)
    }

    fn python_integer_builtin(
        &self,
        file: &File<'source>,
        name: ByteRange,
        work: &mut Work,
    ) -> Option<PythonBuiltin> {
        let text = file.text(name)?;
        if let Some(builtin) = PythonBuiltin::parse(text)
            && matches!(
                self.python_read(file, text, name.start, work),
                Read::Missing
            )
        {
            return Some(builtin);
        }
        let qualified = self.python_library_name(file, name, work)?;
        let (module, name) = qualified.rsplit_once('.')?;
        PythonBuiltin::parse(name).filter(|_| PythonModule::Builtins.matches(module))
    }
}
