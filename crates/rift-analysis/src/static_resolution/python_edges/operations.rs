//! Values of Python expressions that follow from those of their operands.

use rift_syntax::{
    ByteRange, PythonOperation, PythonOperationKind, PythonResult, StaticBindingKind,
};

use super::super::{File, Index, Work};
use super::Value;
use super::elements::{Type, call_at};
use super::lookups::{Step, place};

impl<'source> Index<'source> {
    /// The class or instance an operation gives.
    pub(super) fn python_operation_value(
        &self,
        file: &File<'source>,
        operation: &PythonOperation,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        match operation.kind {
            // An operand can state another result, so only an index asks for the number.
            PythonOperationKind::Number { .. } => None,
            PythonOperationKind::Same { operand } => {
                self.python_step(file, Step::Called(operand), work)
            }
            PythonOperationKind::Either { first, second } => {
                let first = self.python_step(file, Step::Called(first), work)?;
                let second = self.python_step(file, Step::Called(second), work)?;
                match (first, second) {
                    (Value::Instance(first), Value::Instance(second))
                        if place(first) == place(second) =>
                    {
                        Some(Value::Instance(first))
                    }
                    _ => None,
                }
            }
            PythonOperationKind::Indexed { .. } => {
                let element = self.python_operation_type(file, operation, work)?;
                self.python_type_class(&element, work).map(Value::Instance)
            }
            PythonOperationKind::Entered { context, is_async } => {
                let managed = call_at(file, context)
                    .filter(|_| !is_async)
                    .and_then(|call| self.python_managed_class(file, call, work));
                if let Some(class) = managed {
                    return Some(Value::Instance(class));
                }
                match self.python_step(file, Step::Called(context), work)? {
                    Value::Instance(class) => self
                        .python_entered_class(class, is_async, work)
                        .map(Value::Instance),
                    _ => None,
                }
            }
            PythonOperationKind::Await { call } => {
                let (file, annotation) = self.python_awaited_type(file, call, work)?;
                let class = self.python_annotation(file, annotation, work)?;
                Some(Value::Instance(class))
            }
        }
    }

    /// The type stated for what an operation gives.
    pub(super) fn python_operation_type<'index>(
        &'index self,
        file: &'index File<'source>,
        operation: &PythonOperation,
        work: &mut Work,
    ) -> Option<Type<'index, 'source>> {
        match operation.kind {
            PythonOperationKind::Number { .. }
            | PythonOperationKind::Either { .. }
            | PythonOperationKind::Entered { .. } => None,
            PythonOperationKind::Same { operand } => self.python_value_type(file, operand, work),
            PythonOperationKind::Indexed {
                container,
                index,
                is_number,
            } => {
                let index = (index, is_number);
                self.python_indexed_type(file, container, index, work)
            }
            PythonOperationKind::Await { call } => {
                let (file, annotation) = self.python_awaited_type(file, call, work)?;
                Some(Type::Written(file, annotation))
            }
        }
    }

    /// The return type of the `async` function that the expression at `call` calls.
    fn python_awaited_type(
        &self,
        file: &File<'source>,
        call: ByteRange,
        work: &mut Work,
    ) -> Option<(&File<'source>, ByteRange)> {
        let callable = self.edge_python_call(file, call_at(file, call)?, work)?;
        let file = self.files.declaring(callable)?;
        match *file.python_values.get(&callable.symbol.name_range?.end)? {
            StaticBindingKind::PythonFunction {
                annotation,
                result: PythonResult::Coroutine | PythonResult::Unknown,
                ..
            } => Some((file, annotation)),
            _ => None,
        }
    }
}

impl<'source> File<'source> {
    /// The longest operation that starts with `range` and ends inside it.
    pub(super) fn python_longest_operation(
        &self,
        range: ByteRange,
    ) -> Option<&'source PythonOperation> {
        let operations = self.python_operations.get(&range.start)?;
        let inside = operations.partition_point(|operation| operation.range.end <= range.end);
        operations.get(..inside)?.last().copied()
    }

    /// The operation written at exactly `range`.
    pub(super) fn python_operation_at(&self, range: ByteRange) -> Option<&'source PythonOperation> {
        self.python_longest_operation(range)
            .filter(|operation| operation.range == range)
    }
}
