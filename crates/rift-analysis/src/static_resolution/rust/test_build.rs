//! A project test reads its crate with the test predicate set. Paths across
//! a crate boundary still use the key of the library Cargo links.

use rift_syntax::ByteRange;

use super::super::ItemCondition;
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

/// Effective conditions for one reading of the file, shared with the test build.
#[derive(Clone)]
pub(in crate::static_resolution) struct Admissions(std::sync::Arc<[(u64, ItemCondition)]>);

impl ItemCondition {
    const ALL: Self = Self {
        selected: RustAdmission::both(Some(true)),
        builds: RustAdmission::both(Some(true)),
    };
}

impl Admissions {
    /// A condition changes the answer only at an item boundary. Count equal
    /// predicates separately so ending an inner item restores the outer one.
    /// Each reading has two three-valued predicates. Even overlapping
    /// items have a bounded number of distinct pairs of readings. Parent
    /// module selection stays outside this table.
    pub(super) fn new(items: &[(ByteRange, ItemCondition)]) -> Self {
        #[cfg(test)]
        {
            use super::call_admission_tests::ADMISSIONS;
            ADMISSIONS.set(ADMISSIONS.get() + 1);
        }
        let mut events = Vec::new();
        for &(range, item) in items {
            if range.start < range.end {
                let key = (
                    (item.selected.normal, item.selected.test),
                    (item.builds.normal, item.builds.test),
                );
                events.push((range.start, true, key));
                events.push((range.end, false, key));
            }
        }
        events.sort_unstable();
        let mut active = std::collections::BTreeMap::new();
        let mut starts = Vec::new();
        let mut previous = ItemCondition::ALL;
        let reading = |(normal, test)| RustAdmission { normal, test };
        for boundary in events.chunk_by(|a, b| a.0 == b.0) {
            for &(_, entering, key) in boundary {
                let count = active.entry(key).or_insert(0_usize);
                if entering {
                    *count += 1;
                } else {
                    *count -= 1;
                    if *count == 0 {
                        active.remove(&key);
                    }
                }
            }
            let item = active
                .keys()
                .fold(ItemCondition::ALL, |outer, &(selected, builds)| {
                    ItemCondition {
                        selected: outer.selected.inside(reading(selected)),
                        builds: outer.builds.inside(reading(builds)),
                    }
                });
            if item != previous {
                starts.push((boundary[0].0, item));
                previous = item;
            }
        }
        Self(starts.into())
    }

    pub(super) fn at(&self, position: u64) -> ItemCondition {
        let end = self.0.partition_point(|&(start, _)| start <= position);
        self.0[..end]
            .last()
            .map_or(ItemCondition::ALL, |&(_, item)| item)
    }
}

impl File<'_> {
    pub(in crate::static_resolution) fn admission_at(&self, position: u64) -> RustAdmission {
        // The invocation is authored. The candidate expressions inside a
        // shadowed standard macro have no meaning in this placement.
        if self.rust_opaque_argument(position) {
            return RustAdmission::both(Some(false));
        }
        let admission = self.item_admission(position);
        self.rust_placement
            .get()
            .map_or(admission, |placement| admission.inside(*placement))
    }

    /// The condition written in this file, independent of the parent module.
    pub(super) fn item_admission(&self, position: u64) -> RustAdmission {
        self.item_condition(position).selected
    }

    pub(in crate::static_resolution) fn item_condition(&self, position: u64) -> ItemCondition {
        if self.facts.conditional_items().is_empty() {
            return ItemCondition::ALL;
        }
        self.rust_admissions
            .get_or_init(|| Admissions::new(self.states()))
            .at(position)
    }

    pub(in crate::static_resolution) fn visible_from(
        &self,
        range: ByteRange,
        position: u64,
    ) -> bool {
        if self.facts.conditional_items().is_empty() {
            return true;
        }
        let item = self.admission_at(range.start);
        if self.guard(position).is_some() {
            return self.admits(range, position) && !item.test_only();
        }
        if self.admission_at(position).test_only() {
            item.test != Some(false)
        } else {
            !item.test_only() && item.admitted() != Some(false)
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
            file.rust_placement.get_or_init(|| RustAdmission {
                normal: Some(false),
                test: Some(true),
            });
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
        file.admission_at(position).test_only()
    }

    /// Only the crate containing the test is compiled with the test predicate.
    pub(super) fn reader_test_crate(&self, file: &File<'source>, position: u64) -> Option<&str> {
        let key = self.file_module_paths(file)?.base.first()?;
        (is_test(key) || file.admission_at(position).test_only())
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
                file.admission_at(target.symbol.item_range.start).test == Some(true)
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

impl<'source> File<'source> {
    /// Read the same syntax and declarations with the test module selection.
    fn test_read(&self, work: &mut super::Work) -> Option<Self> {
        let mut file = Self::unread(self.document, self.facts);
        file.rust_crate_context = self.rust_crate_context;
        file.rust_placement
            .set(RustAdmission {
                normal: Some(false),
                test: Some(true),
            })
            .ok()?;
        file.conditions.clone_from(&self.conditions);
        file.rust_admissions = self.rust_admissions.clone();
        let next = std::cell::Cell::new(0_usize);
        let admitted = |_: Target<'source>| {
            let at = next.get();
            next.set(at + 1);
            self.package_binding_admission
                .get(at)
                .copied()
                .unwrap_or(false)
        };
        file.index(&admitted, work, Some(self.declarations()))?;
        Some(file)
    }
}

impl<'source> super::super::Index<'source> {
    /// The second target of a call compiled under both module selections.
    /// Keep the cache of inferred receiver types separate for each build.
    pub(in crate::static_resolution) fn test_call(
        &self,
        file: &File<'source>,
        call: &rift_syntax::StaticCall,
        normal: &super::super::StaticOccurrence,
        state: &mut Option<(Option<File<'source>>, super::Work)>,
    ) -> Option<super::super::StaticOccurrence> {
        if file.language != Some(rift_syntax::ShippedLanguage::Rust)
            || !self.rust_input.namespace().is_local()
            || file.admission_at(call.range.start) != RustAdmission::both(Some(true))
        {
            return None;
        }
        let (test, work) = state.get_or_insert_with(|| {
            let mut work = super::Work::new();
            (file.test_read(&mut work), work)
        });
        let other = self.call_occurrence(test.as_ref()?, call, work)?;
        (other.target_binding != normal.target_binding || other.target != normal.target)
            .then_some(other)
    }
}
