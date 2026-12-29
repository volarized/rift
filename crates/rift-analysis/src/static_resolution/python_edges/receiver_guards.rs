//! Python receiver types established by guards over checked and conditionally assigned values.

use std::cmp::Reverse;
use std::collections::BTreeSet;

use rift_syntax::{ByteRange, PythonBuiltin, StaticBinding, StaticBindingKind};

use super::super::{File, Index, Target, Work};
use super::star_imports::StarName;
use super::{ReceiverJoin, Scope, ScopeLookup, Value};

impl<'source> Index<'source> {
    /// What `name` holds at `position`, where its binding gives it `value` and `isinstance`
    /// checks before the read can tell more. A check for a class that is no declaration of the
    /// selected sources tells nothing.
    pub(super) fn python_checked_value(
        &self,
        file: &File<'source>,
        name: &str,
        position: u64,
        mut value: Option<Value<'source>>,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        for check in self.python_checks(file, name, position, work).iter().rev() {
            if let StaticBindingKind::PythonGuard { annotation } = check.kind
                && let Some(checked) = self.python_annotation(file, annotation, work)
            {
                value = Some(self.python_narrowed(value, checked, work));
            }
        }
        value
    }

    /// The `isinstance` checks that hold for a read of `name` at `position`, the closest one
    /// first, and one for each class as written.
    fn python_checks(
        &self,
        file: &File<'source>,
        name: &str,
        position: u64,
        work: &mut Work,
    ) -> Vec<&'source StaticBinding> {
        let around = ByteRange {
            start: position,
            end: position.saturating_add(1),
        };
        let (mut checks, bindings): (Vec<&StaticBinding>, Vec<_>) = file
            .bindings_around(name, around)
            .partition(|binding| matches!(binding.kind, StaticBindingKind::PythonGuard { .. }));
        checks.retain(|check| check.scope.contains(position) && check.available_from <= position);
        if checks.is_empty() || file.blocked(position) {
            return Vec::new();
        }
        let scope = match file.python_scope(&bindings, position, work) {
            ScopeLookup::Found(selected) => Some(selected.scope),
            ScopeLookup::Missing => None,
            ScopeLookup::Blocked => return Vec::new(),
        };
        checks.sort_unstable_by_key(|check| Reverse(check.name.start));
        let mut classes = BTreeSet::new();
        let checks = checks
            .into_iter()
            // A smaller scope binds a name of its own.
            .filter(|check| scope.is_none_or(|scope| scope.holds(Scope::of(file, check))))
            .filter(|check| match check.kind {
                StaticBindingKind::PythonGuard { annotation } => {
                    classes.insert(file.text(annotation))
                }
                _ => false,
            })
            // What ends a check ends the ones before it.
            .take_while(|check| file.python_guard_available(check, position, work))
            .collect::<Vec<_>>();
        let builtin = PythonBuiltin::Isinstance.as_str();
        // A star import can bind the `isinstance` a check reads.
        if !checks.is_empty()
            && !matches!(
                self.python_star(file, builtin, position, work),
                StarName::None
            )
        {
            return Vec::new();
        }
        checks
    }

    /// What `value` is once a check found it to be an instance of `checked`: one of `checked`
    /// in place of the classes that it inherits, beside the others. A class object and a
    /// module keep the members they have.
    fn python_narrowed(
        &self,
        value: Option<Value<'source>>,
        checked: Target<'source>,
        work: &mut Work,
    ) -> Value<'source> {
        let Some(value) = value else {
            return Value::Instance(checked);
        };
        let (class, mut known) = match self.python_receiver(value.clone(), work) {
            None => return Value::Instance(checked),
            Some(Value::Instance(class)) => (class, Vec::new()),
            Some(Value::Checked { class, checked }) => (class, checked),
            Some(Value::Symbol(_) | Value::Member { .. } | Value::Module(_)) => return value,
        };
        let is_known = |class: &Target<'source>| self.python_inherits(*class, checked);
        if is_known(&class) || known.iter().any(is_known) {
            return value;
        }
        known.retain(|class| !self.python_inherits(checked, *class));
        let class = if self.python_inherits(checked, class) {
            checked
        } else {
            known.push(checked);
            class
        };
        if known.is_empty() {
            Value::Instance(class)
        } else {
            Value::Checked {
                class,
                checked: known,
            }
        }
    }

    pub(super) fn python_guarded_receiver(
        &self,
        file: &File<'source>,
        name: &str,
        scope: Scope,
        position: u64,
        candidates: impl Iterator<Item = &'source StaticBinding>,
        work: &mut Work,
    ) -> Option<&'source StaticBinding> {
        let guarded = file.python_guarded_use(name, position, work)?;
        if (!scope.module && file.class_scopes.contains(&scope.range))
            || (scope.module && !self.python_module_slot_available(file, name, work))
        {
            return None;
        }
        for &binding in file.by_name.get(name)? {
            if (scope.module && binding.kind == StaticBindingKind::PythonGlobal)
                || (Scope::of(file, binding) == scope
                    && binding.name.start > guarded
                    && binding.name.start < position)
            {
                return None;
            }
        }
        self.python_agreed_receiver(file, candidates, ReceiverJoin::NonNone, work)
    }
}

impl File<'_> {
    fn python_guarded_use(&self, name: &str, position: u64, work: &mut Work) -> Option<u64> {
        let callable = self
            .enclosing_callable(ByteRange {
                start: position,
                end: position.checked_add(1)?,
            })
            .map(|owner| owner.symbol.item_range);
        for &(checked, consequence) in self.python_non_none.get(name)?.iter().rev() {
            work.charge();
            if !consequence.contains(position) {
                continue;
            }
            let owner = self
                .enclosing_callable(checked)
                .map(|owner| owner.symbol.item_range);
            if owner != callable {
                continue;
            }
            for expression in self
                .facts
                .expression_scopes()
                .iter()
                .chain(self.facts.loops())
            {
                if expression.contains(position) && !expression.encloses(checked) {
                    return None;
                }
            }
            return Some(checked.start);
        }
        None
    }
}
