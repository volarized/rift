//! A project test reads its crate with the test predicate set. Paths across
//! a crate boundary still use the key of the library Cargo links.

use rift_syntax::ByteRange;

use super::stated_rows::Stated;
use super::{File, Namespaces, Target, record_declaration, same_declaration};
use crate::analyzer::module::RustAdmission;

pub(super) const TEST: &str = "@test";

pub(super) fn test_key(key: &str) -> String {
    if key.ends_with(TEST) {
        key.to_owned()
    } else {
        format!("{key}{TEST}")
    }
}

pub(super) fn is_test(key: &str) -> bool {
    key.ends_with(TEST)
}

pub(super) fn in_test(path: &mut [String]) {
    if let Some(key) = path.first_mut()
        && !is_test(key)
    {
        key.push_str(TEST);
    }
}

pub(super) fn normal(path: &[String]) -> Option<Vec<String>> {
    let name = path.first()?.strip_suffix(TEST)?;
    let mut plain = path.to_vec();
    name.clone_into(&mut plain[0]);
    Some(plain)
}

pub(super) fn same_module(left: &[String], right: &[String]) -> bool {
    left == right
        || left.len() == right.len()
            && left.first().zip(right.first()).is_some_and(|(a, b)| {
                a.strip_suffix(TEST).unwrap_or(a) == b.strip_suffix(TEST).unwrap_or(b)
                    && left[1..] == right[1..]
            })
}

impl File<'_> {
    pub(super) fn rust_admission(&self, position: u64) -> RustAdmission {
        let admission = self.item_admission(position);
        if self.rust_test_module.get().is_some() {
            return RustAdmission {
                normal: Some(false),
                test: admission.test,
            };
        }
        admission
    }

    /// The condition written in this file, independent of the parent module.
    pub(super) fn item_admission(&self, position: u64) -> RustAdmission {
        let all = RustAdmission::both(Some(true));
        if self.facts.conditional_items().is_empty() {
            return all;
        }
        if let Some(carried) = &self.carried
            && carried.source.conditions.len() <= crate::static_resolution::SCANNED_BINDINGS_MAX
        {
            return carried
                .source
                .conditions
                .iter()
                .filter(|(range, _)| range.contains(position))
                .fold(all, |all, (_, item)| all.inside(*item));
        }
        self.conditions.admission(position)
    }

    pub(in crate::static_resolution) fn visible_from(
        &self,
        range: ByteRange,
        position: u64,
    ) -> bool {
        if self.facts.conditional_items().is_empty() {
            return true;
        }
        let item = self.rust_admission(range.start);
        if self.rust_admission(position).test_only() {
            item.test != Some(false)
        } else {
            !item.test_only()
        }
    }
}

impl<'source> Namespaces<'source> {
    /// A shared file can have a different declaring module in each crate.
    pub(super) fn select_build(&self, file: &File<'source>) {
        if self
            .file_module_paths(file)
            .and_then(|scope| scope.base.first())
            .is_some_and(|key| is_test(key))
        {
            file.rust_test_module.get_or_init(|| ());
        }
    }

    pub(super) fn test_only(&self, target: Target<'source>) -> bool {
        let path = target.file.path.as_str();
        let Some(file) = self.source_files.0.get(path) else {
            return false;
        };
        let position = target.symbol.item_range.start;
        if let Some(module) = self.shared_module(target) {
            return self.shared_files[&(path, module)]
                .base
                .first()
                .is_some_and(|key| is_test(key))
                || file.item_admission(position).test_only();
        }
        file.rust_admission(position).test_only()
    }

    /// Only the crate containing the test is compiled with the test predicate.
    pub(super) fn reader_test_crate(&self, file: &File<'source>, position: u64) -> Option<&str> {
        let key = self.file_module_paths(file)?.base.first()?;
        (is_test(key) || file.rust_admission(position).test_only())
            .then_some(key.strip_suffix(TEST).unwrap_or(key))
    }

    /// The normal crate key for an implementation, even in a test-only module.
    pub(super) fn implementation_crate(&self, file: &File<'source>) -> Option<&str> {
        let key = self.file_module_paths(file)?.base.first()?;
        Some(key.strip_suffix(TEST).unwrap_or(key))
    }

    /// Resolve members in the caller's build, including implementations that
    /// the test module adds to a type declared outside it.
    pub(super) fn reader_path(
        &self,
        file: &File<'source>,
        position: u64,
        target: Target<'source>,
    ) -> Option<Vec<String>> {
        let mut path = self.key_path(target)?;
        if let Some(key) = self.reader_test_crate(file, position)
            && path.first()?.as_str() == key
        {
            in_test(&mut path);
        }
        Some(path)
    }

    pub(super) fn in_test_build(&self, target: Target<'source>) -> bool {
        record_declaration(target);
        self.source_files
            .0
            .get(target.file.path.as_str())
            .is_some_and(|file| {
                file.rust_admission(target.symbol.item_range.start).test == Some(true)
            })
    }

    /// The two sets of declarations compete in the same lookup step.
    pub(super) fn test_declarations(
        &self,
        test: Stated<'source>,
        normal: Stated<'source>,
    ) -> Stated<'source> {
        match (test, normal) {
            (test, Stated::Declared(target)) if !self.in_test_build(target) => test,
            (Stated::Missing, other) | (other, Stated::Missing) => other,
            (Stated::Declared(a), Stated::Declared(b)) if same_declaration(a, b) => test,
            _ => Stated::Ambiguous,
        }
    }
}
