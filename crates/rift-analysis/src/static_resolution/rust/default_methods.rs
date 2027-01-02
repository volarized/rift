//! Defaults joined to the retained implementations of one owner.

use super::receivers::CallPlace;
use super::stated_rows::{PathKey, Stated, address};
use super::{Method, Namespace, Namespaces, record_declaration};
use crate::static_resolution::File;
use crate::static_resolution::replay::askers::Stage;
use crate::static_resolution::replay::lookups::{
    TableName, record_below, record_bindings, record_row,
};

fn remaining_methods(left: usize, mut counts: impl Iterator<Item = usize>) -> Option<usize> {
    counts.try_fold(left, |left, count| left.checked_sub(count.max(1)))
}

impl<'source> Namespaces<'source> {
    /// Do not probe a prefix when the remaining implementations could win.
    pub(super) fn candidate_methods(
        &self,
        at: CallPlace<'_, 'source>,
        path: &[String],
    ) -> Option<Vec<Method<'source>>> {
        let plain = super::test_build::normal(path);
        let mut left = super::METHODS_MAX;
        for path in std::iter::once(path).chain(plain.as_deref()) {
            let (_, owner) = path.split_last()?;
            record_below(TableName::TraitImplementations.into(), owner);
            if let Some(rows) = self.landings.implementations.get(&PathKey::new(owner)) {
                left = remaining_methods(left, rows.iter().map(|row| row.1.len()))?;
            }
        }
        let mut methods = self.methods_at(path);
        let (file, position, _) = at;
        if let Some(source) = file.guard(position) {
            methods.retain(|method| {
                self.source_files
                    .naming(method.target)
                    .and_then(|owner| owner.conditions_at(method.target.symbol.item_range.start))
                    .is_none_or(|target| source.permits(target))
            });
            // Keep the normal checks for visibility, receiver and type
            // arguments even when only this body can use the method.
            match self.guarded(file, position, path, TableName::Methods) {
                Stated::Missing => {}
                Stated::Ambiguous => return None,
                Stated::Declared(target) => {
                    if !methods
                        .iter()
                        .any(|method| super::same_declaration(method.target, target))
                    {
                        let owner = self.source_files.naming(target)?;
                        methods.push(Method {
                            target,
                            implementation: super::inherent_member(owner, target.symbol)?,
                            implementation_file: target.file.path.as_str(),
                            provided: None,
                            conditional: false,
                        });
                    }
                }
            }
        }
        Some(methods)
    }

    pub(super) fn add_default_methods(&self, path: &[String], methods: &mut Vec<Method<'source>>) {
        if self.member_stage != Stage::FINISHED {
            return;
        }
        let Some((member, owner)) = path.split_last() else {
            return;
        };
        let key = PathKey::new(owner);
        let form = TableName::TraitImplementations.into();
        record_below(form, owner);
        let Some(rows) = self.landings.implementations.get(&key) else {
            return;
        };
        let mut overridden = methods
            .iter()
            .map(|method| (method.implementation_file, method.implementation.range))
            .collect::<std::collections::BTreeSet<_>>();
        for row in rows.iter() {
            record_row(
                form,
                &key.member(row.0.as_str()).to_path(),
                Some(address(row)),
                |state| state(row.0.as_str()),
            );
            for provided in row.1.iter() {
                if provided.has_predicates() {
                    continue;
                }
                let Some(file) = self.sources().source(provided.file.as_str(), None) else {
                    continue;
                };
                let Some(implementation) = file
                    .facts
                    .static_facts()
                    .and_then(|facts| facts.inherent_impls().get(provided.ordinal))
                else {
                    continue;
                };
                if overridden.contains(&(file.path.as_str(), implementation.range)) {
                    continue;
                }
                let Some(declared) = self
                    .declared(Namespace::Type, &provided.declared.to_path())
                    .target()
                else {
                    continue;
                };
                let mut path = provided.declared.to_path();
                path.push(member.clone());
                if let Some(target) = self.member_at(&path)
                    && target.symbol.body_range.is_some()
                {
                    overridden.insert((file.path.as_str(), implementation.range));
                    record_declaration(target);
                    methods.push(Method {
                        target,
                        implementation,
                        implementation_file: file.path.as_str(),
                        provided: Some(declared),
                        conditional: provided.conditional,
                    });
                }
            }
        }
    }

    /// The default row already records the header; only its bindings are read here.
    pub(super) fn method_file(&self, method: Method<'source>) -> Option<&File<'source>> {
        if method.is_default() {
            record_bindings(method.implementation_file);
            self.source_files.0.get(method.implementation_file)
        } else {
            self.source_files.naming(method.target)
        }
    }
}

impl Method<'_> {
    pub(super) const fn is_default(self) -> bool {
        self.provided.is_some()
    }
}

#[test]
fn the_method_budget_covers_both_placements_before_selecting_a_target() {
    let left = remaining_methods(super::METHODS_MAX, [super::METHODS_MAX - 2].into_iter())
        .expect("two left");
    assert_eq!(remaining_methods(left, [1, 1].into_iter()), Some(0));
    assert_eq!(remaining_methods(left, [1, 2].into_iter()), None);
    assert_eq!(remaining_methods(left, [0, 0, 0].into_iter()), None);
}
