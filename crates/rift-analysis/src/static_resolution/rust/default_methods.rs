//! Defaults joined to the retained implementations of one owner.

use super::stated_rows::{PathKey, address};
use super::{Method, Namespace, Namespaces, record_declaration};
use crate::static_resolution::File;
use crate::static_resolution::replay::askers::Stage;
use crate::static_resolution::replay::lookups::{
    TableName, record_below, record_bindings, record_row,
};

impl<'source> Namespaces<'source> {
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
                let overridden = methods.iter().any(|method| {
                    method.implementation_file == file.path.as_str()
                        && method.implementation.range == implementation.range
                });
                if overridden {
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
