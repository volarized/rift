//! References from written TypeScript declaration property selectors.

use rift_protocol::language::ShippedLanguage;
use std::collections::BTreeMap;

use rift_core::ReferenceRole;
use rift_provider::NormalizedTarget;
use rift_syntax::{
    ByteRange, CheckedKeyofBound, CheckedPropertySelector, StaticBindingKind, TypeScriptDialect,
};

use super::javascript::{MemberMode, js_binding};
use super::replay::record_tree;
use super::{File, Index, StaticOccurrence, StaticResolution, Target, Work, is_declaration_file};

/// The members one file has looked up, by the owner's file, its name and the selector.
pub(super) type KeyofMemberCache<'source> =
    BTreeMap<(&'source str, ByteRange, &'source str), Option<Vec<Target<'source>>>>;

/// The selectors through `keyof` in one file, by what bounds their key.
#[derive(Default)]
pub(super) struct KeyofRequests {
    pub(super) parameters: Vec<CheckedPropertySelector>,
    pub(super) conditional: Vec<CheckedPropertySelector>,
}

impl<'source> Index<'source> {
    /// Records the property selectors of a declaration file, and returns those through
    /// `keyof` for their own stages.
    pub(super) fn typescript_property_selectors(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) -> KeyofRequests {
        let mut keyof = KeyofRequests::default();
        let document = file.document;
        let facts = document.facts;
        if !file.language.is_some_and(ShippedLanguage::is_typescript)
            || !is_declaration_file(document.path.as_str())
            || !facts.declaration_syntax_complete()
            || !document.source.contains(['[', '{'])
        {
            return keyof;
        }
        work.charge();
        let provider = TypeScriptDialect::TypeScript.provider();
        let selectors = facts.syntax_limits().and_then(|limits| {
            let source = document.syntax_source();
            provider.checked_property_selectors(source, limits).ok()
        });
        for selector in selectors.into_iter().flatten() {
            if let CheckedPropertySelector::KeyofIndexedAccess { proof, .. } = selector {
                match proof {
                    CheckedKeyofBound::Parameter => &mut keyof.parameters,
                    CheckedKeyofBound::TrueBranch { .. } => &mut keyof.conditional,
                }
                .push(selector);
                continue;
            }
            work.charge();
            result.record(self.checked_property_selector(file, selector, work));
        }
        keyof
    }

    /// Records the members that the `keyof` selectors `requests` of `using` can name.
    pub(super) fn typescript_keyof_members(
        &self,
        using: &File<'source>,
        requests: Vec<CheckedPropertySelector>,
        cache: &mut KeyofMemberCache<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        for selector in requests {
            let CheckedPropertySelector::KeyofIndexedAccess {
                owner,
                bound,
                key,
                parameter,
                proof,
                member,
                selector,
            } = selector
            else {
                continue;
            };
            work.charge();
            if !self.type_parameter_matches(using, key, parameter, work)
                || matches!(proof, CheckedKeyofBound::TrueBranch { key: test }
                    if !self.type_parameter_matches(using, test, parameter, work))
            {
                continue;
            }
            let Some(owner) = self.keyof_owner(using, owner, bound, work) else {
                continue;
            };
            let Some(name) = using.text(member) else {
                continue;
            };
            let Some(anchor) = owner.symbol.name_range else {
                continue;
            };
            let cache_key = (owner.file.path.as_str(), anchor, name);
            let targets = cache
                .entry(cache_key)
                .or_insert_with(|| self.closed_keyof_targets(owner, anchor, name, work));
            let Some(targets) = targets else {
                continue;
            };
            for &target in targets.iter() {
                work.charge();
                let occurrence = self
                    .occurrence(using, selector, selector, ReferenceRole::Unknown, target)
                    .filter(|occurrence| matches!(occurrence.target, NormalizedTarget::Symbol(_)));
                result.record(occurrence);
            }
        }
    }

    fn type_parameter_matches(
        &self,
        using: &File<'source>,
        key: ByteRange,
        parameter: ByteRange,
        work: &mut Work,
    ) -> bool {
        using.text(key).is_some_and(|name| {
            js_binding(
                using,
                &self.javascript,
                name,
                key.start,
                ReferenceRole::Type,
                work,
            )
            .is_some_and(|local| local.kind == StaticBindingKind::Shadow && local.name == parameter)
        })
    }

    fn keyof_owner(
        &self,
        using: &File<'source>,
        owner: ByteRange,
        bound: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let owner = self.javascript_declared_type(using, owner, work)?;
        let bound = self.javascript_declared_type(using, bound, work)?;
        (owner.file.path == bound.file.path && std::ptr::eq(owner.symbol, bound.symbol))
            .then_some(owner)
    }

    fn closed_keyof_targets(
        &self,
        owner: Target<'source>,
        anchor: ByteRange,
        selector: &str,
        work: &mut Work,
    ) -> Option<Vec<Target<'source>>> {
        let path = owner.file.path.as_str();
        record_tree(path);
        let file = self.files.get(path)?;
        if file.named(owner.symbol.qualified_name.as_str()).len() != 1 {
            return None;
        }
        let document = file.document;
        if !document.facts.declaration_syntax_complete()
            || !is_declaration_file(document.path.as_str())
        {
            return None;
        }
        let limits = document.facts.syntax_limits()?;
        let source = document.syntax_source();
        let ranges = TypeScriptDialect::TypeScript
            .provider()
            .closed_keyof_members(source, limits, anchor, selector)
            .ok()??;
        ranges
            .into_iter()
            .map(|range| {
                work.charge();
                let target = file.target_at(range)?;
                target.admitted_path()?;
                Some(target)
            })
            .collect()
    }

    fn checked_property_selector(
        &self,
        file: &File<'source>,
        selector: CheckedPropertySelector,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let (written, target) = match selector {
            CheckedPropertySelector::IndexedAccess { owner, selector } => {
                let name = file.text(selector)?;
                if name.trim() != name || name.contains('.') {
                    return None;
                }
                let owner = self.javascript_declared_type(file, owner, work)?;
                let member = self.javascript_class_member(
                    owner,
                    name,
                    MemberMode::Instance,
                    ReferenceRole::Read,
                    work,
                )?;
                (selector, member)
            }
            CheckedPropertySelector::DestructuredParameter { selector, property } => {
                (selector, file.target_at(property)?)
            }
            CheckedPropertySelector::KeyofIndexedAccess { .. } => return None,
        };
        let occurrence = self.occurrence(file, written, written, ReferenceRole::Unknown, target)?;
        matches!(occurrence.target, NormalizedTarget::Symbol(_)).then_some(occurrence)
    }
}
