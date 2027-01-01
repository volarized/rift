//! Runtime member writes invalidate a selected slot through its resolved owner.

use rift_protocol::read::SymbolKind;

use super::super::{File, Index, Target, Work};
use super::Value;
use super::lookups::Asked;

impl<'source> Index<'source> {
    fn python_written_receiver(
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
