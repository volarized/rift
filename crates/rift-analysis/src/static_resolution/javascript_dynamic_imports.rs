//! Exports selected from the namespace fulfilled by a fixed import call.

use super::javascript::{ImportKind, ModuleMode, js_binding};
use super::javascript_exports::Exports;
use super::{File, Index, Target, Work};
use rift_core::ReferenceRole;
use rift_syntax::{ByteRange, StaticValueKind};

impl<'source> Index<'source> {
    pub(super) fn javascript_dynamic_target(
        &self,
        file: &File<'source>,
        range: ByteRange,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if file.facts.javascript_dynamic_imports().is_empty() {
            return None;
        }
        let (module, name) = if let Some(member) = file.members.get(&range).copied().flatten() {
            let (module, None) = self.javascript_dynamic_value(file, member.receiver, work)? else {
                return None;
            };
            (module, file.text(member.member?)?)
        } else {
            let (module, Some(name)) = self.javascript_dynamic_value(file, range, work)? else {
                return None;
            };
            (module, name)
        };
        let imported = self.javascript_specifier_file(file, module, ImportKind::Dynamic, work)?;
        let exports = Exports {
            files: &self.files,
            modes: &self.javascript,
            names: None,
        };
        let resolved = exports.resolve_imported(
            (file, file.text(module)?),
            imported,
            name,
            (ModuleMode::Esm, ImportKind::Dynamic),
            role,
            work,
        )?;
        self.javascript_export_value(resolved, role, work)
    }

    fn javascript_dynamic_value(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<(ByteRange, Option<&'source str>)> {
        let mut destructured = None;
        work.javascript_chain(file, range, |work, range, next| {
            if let Some(value) = file.javascript_values().get(&range) {
                match value.kind {
                    StaticValueKind::DynamicImport => {
                        let key = value.alternative.and_then(|key| file.text(key));
                        if key.is_some() && destructured.is_some() {
                            return None;
                        }
                        return Some((value.value, key.or(destructured)));
                    }
                    StaticValueKind::DestructuredValue => {
                        if destructured.is_some() {
                            return None;
                        }
                        destructured = Some(file.text(value.alternative?)?);
                    }
                    StaticValueKind::Parenthesized => {}
                    _ => return None,
                }
                *next = Some(value.value);
                return None;
            }
            let binding = js_binding(
                file,
                &self.javascript,
                file.text(range)?,
                range.start,
                ReferenceRole::Read,
                work,
            )?;
            if file.javascript_binding_reassigned(binding)
                || file.declared_types.contains_key(&binding.name)
            {
                return None;
            }
            if let Some(value) = file.javascript_values().get(&binding.name) {
                *next = Some(value.range);
                return None;
            }
            let initializer = Self::javascript_alias_initializer(file.target_at(binding.name)?)?;
            *next = Some(initializer);
            None
        })
    }
}
