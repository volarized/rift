//! Calls through local bindings that retain one function value.

use rift_syntax::{ByteRange, StaticBinding, StaticBindingKind, StaticCall, StaticCallee};

use super::receiver_owners::Callable;
use super::reference_owners::VALUES_FOLLOWED_MAX;
use super::{
    Namespaces, ReadCrate, Target, Work, callable_value, is_value_binding, path_segments,
    replaced_item_use,
};
use crate::static_resolution::{Binding, File};

impl<'source> Namespaces<'source> {
    /// Follows one initializer per binding, never an assignment or an arbitrary expression.
    pub(super) fn copied_callable(
        &self,
        file: &File<'source>,
        binding: &'source StaticBinding,
        work: &mut Work,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        let mut followed = Vec::new();
        let found = self.read_callable(file, binding, &mut followed, work);
        self.keep_callable(file, &followed, found, work);
        found
    }

    fn read_callable(
        &self,
        file: &File<'source>,
        mut binding: &'source StaticBinding,
        followed: &mut Vec<ByteRange>,
        work: &mut Work,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        for _ in 0..VALUES_FOLLOWED_MAX {
            work.charge();
            if let Callable::Known(found) = self.cached_callable(file, binding.name, work) {
                return found;
            }
            followed.push(binding.name);
            let StaticBindingKind::RustValue {
                initializer,
                mutable: false,
            } = binding.kind
            else {
                return None;
            };
            if file.conditional(initializer) || replaced_item_use(file, initializer) {
                return None;
            }
            let parts = path_segments(file.text(initializer)?, work)?;
            if let [name] = parts.as_slice()
                && let Binding::Found(next) =
                    file.binding(name, initializer.start, is_value_binding, work)
                && matches!(next.kind, StaticBindingKind::RustValue { .. })
            {
                binding = next;
                continue;
            }
            let call = StaticCall {
                range: initializer,
                callee_range: initializer,
                callee: if parts.len() == 1 {
                    StaticCallee::Direct
                } else {
                    StaticCallee::Qualified
                },
            };
            return self
                .call_in_crate(file, &call, work)
                .filter(|(target, _)| callable_value(target));
        }
        work.rust_owners.end_walk(file, "function values");
        None
    }
}
