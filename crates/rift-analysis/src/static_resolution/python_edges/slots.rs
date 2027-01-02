//! Runtime member writes invalidate a selected slot through its resolved owner.

use super::super::replay::python::Invocation;
use rift_protocol::read::SymbolKind;
use rift_syntax::ByteRange;
use std::collections::BTreeMap;

use super::super::{File, Index, Target, Work};
use super::Value;
use super::lookups::Asked;

impl<'source> Index<'source> {
    pub(super) fn python_written_receiver(
        &self,
        path: &str,
        range: rift_syntax::ByteRange,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        let file = self.files.get(path)?;
        self.python_once(file, Asked::Receiver(range), work, |work| {
            let value = self.python_name(file, range, work)?;
            self.python_receiver(value, work)
        })
    }

    pub(super) fn python_module_slot_available(
        &self,
        file: &File<'source>,
        name: &str,
        work: &mut Work,
    ) -> bool {
        self.python.writes(name).all(|(path, range)| {
            work.charge();
            if work.python_importing
                && let Some(function) = self
                    .files
                    .get(path)
                    .and_then(|file| file.python_function_body(range))
                && self.python.deferred(path, function)
            {
                return true;
            }
            // A writer static lookup cannot resolve is not attributed to this module.
            !matches!(
                self.python_written_receiver(path, range, work),
                Some(Value::Symbol(target))
                    if target.symbol.kinds.contains(&SymbolKind::Module)
                        && self.python.same_module(
                            target.file.path.as_str(), file.document.path.as_str(),
                        )
            )
        })
    }

    pub(super) fn python_member_slot_available(
        &self,
        class: Target<'source>,
        instance: bool,
        name: &str,
        declaration: Target<'source>,
        work: &mut Work,
    ) -> bool {
        if !declaration.symbol.kinds.contains(&SymbolKind::Callable)
            && !declaration
                .symbol
                .kinds
                .contains(&SymbolKind::Constructible)
        {
            return true;
        }
        // An instance write goes through a property's setter and leaves its slot in place.
        let property = declaration.symbol.kinds.contains(&SymbolKind::Property);
        if instance
            && !property
            && !self.python_instance_slot_available(class, name, declaration, work)
        {
            return false;
        }
        self.python.writes(name).all(|(path, range)| {
            work.charge();
            let receiver = self.python_written_receiver(path, range, work);
            let (written, instance_write, checked) = match receiver {
                Some(Value::Symbol(target))
                    if target.symbol.kinds.contains(&SymbolKind::Module) =>
                {
                    return true;
                }
                Some(Value::Symbol(target)) => (target, false, Vec::new()),
                Some(Value::Instance(target)) if instance && !property => {
                    (target, true, Vec::new())
                }
                Some(Value::Checked { class, checked }) if instance && !property => {
                    (class, true, checked)
                }
                // A writer static lookup cannot resolve is not attributed to this class.
                Some(
                    Value::NoClass
                    | Value::Instance(_)
                    | Value::Checked { .. }
                    | Value::Member { .. }
                    | Value::Module(_),
                )
                | None => return true,
            };
            std::iter::once(written).chain(checked).all(|written| {
                self.python_slot_relation(class, written, declaration, instance_write, work)
                    == Some(false)
            })
        })
    }

    pub(super) fn python_generated_slot_available(
        &self,
        class: Target<'source>,
        name: &str,
        work: &mut Work,
    ) -> bool {
        self.python_own_member(class, name, work).is_none()
            && self.python.writes(name).all(|(path, range)| {
                !matches!(
                    self.python_written_receiver(path, range, work),
                    Some(Value::Symbol(written))
                        if written.file.path == class.file.path
                            && written.symbol.item_range == class.symbol.item_range
                )
            })
    }
}

impl<'source> File<'source> {
    // Default arguments and decorators run outside the function body.
    pub(super) fn python_function_body(&self, range: ByteRange) -> Option<&'source str> {
        let symbol = self.enclosing_callable(range)?.symbol;
        symbol.body_range.filter(|body| body.encloses(range))?;
        Some(&symbol.qualified_name)
    }
}

impl<'source> Index<'source> {
    /// Follow calls from module and class bodies, including decorators and possible
    /// callback arguments. Storing the function alone never executes its body.
    pub(in crate::static_resolution) fn python_invocations(
        &self,
        file: &File<'source>,
        work: &mut Work,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Invocation> {
        let mut rows = Vec::new();
        for symbol in file.document.facts.symbols() {
            if cancelled() {
                return Vec::new();
            }
            if symbol.kinds.contains(&SymbolKind::Callable) {
                rows.push(Invocation::Function(
                    symbol.name.as_str().into(),
                    symbol.qualified_name.as_str().into(),
                ));
            }
        }
        for binding in file.facts.bindings() {
            if cancelled() {
                return Vec::new();
            }
            if let rift_syntax::StaticBindingKind::PythonMemberWrite { receiver } = binding.kind
                && let Some(name) = file.python_function_body(receiver)
            {
                rows.push(Invocation::Writer(name.into()));
            }
        }
        let calls = file.facts.calls();
        // The prefix maximum covers nested calls too. A plain read outside
        // all calls can only store or inspect the function.
        let mut ends = BTreeMap::<u64, u64>::new();
        for call in calls {
            if cancelled() {
                return Vec::new();
            }
            work.charge();
            let end = ends.entry(call.range.start).or_default();
            *end = (*end).max(call.range.end);
        }
        let mut furthest = 0;
        for end in ends.values_mut() {
            furthest = furthest.max(*end);
            *end = furthest;
        }
        let callbacks = file
            .facts
            .references()
            .iter()
            .take_while(|_| !cancelled())
            .filter(|reference| reference.role == rift_core::ReferenceRole::Read)
            .map(|reference| reference.target)
            .filter(|range| {
                ends.range(..=range.start)
                    .next_back()
                    .is_some_and(|(_, end)| *end >= range.end)
            });
        for range in callbacks.chain(calls.iter().map(|call| call.callee_range)) {
            work.charge();

            if cancelled() {
                return Vec::new();
            }
            let caller = file.python_function_body(range).unwrap_or("");
            let attempt = crate::resolution_budget::Lookup::start();
            let target = self
                .edge_python_name(file, range, work)
                .and_then(|target| self.python_callable_alias(target, work));
            if attempt.refused() {
                continue;
            }
            if let Some(target) = target {
                let path = target.file.path.as_str();
                let name = target.symbol.qualified_name.as_str();
                if target.symbol.kinds.contains(&SymbolKind::Constructible) {
                    for method in ["__new__", "__init__"] {
                        rows.push(Invocation::Call(
                            caller.into(),
                            path.into(),
                            format!("{name}.{method}").into(),
                        ));
                    }
                } else {
                    rows.push(Invocation::Call(caller.into(), path.into(), name.into()));
                }
            } else if let Some(name) = file.text(range).and_then(|text| text.rsplit('.').next()) {
                rows.push(Invocation::Call(
                    caller.into(),
                    "".into(),
                    name.trim().into(),
                ));
            }
        }
        rows
    }
}
