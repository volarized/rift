//! Places literal bodies written in assignments to checked local object members.

use rift_syntax::{EcmaScriptNodeKind, EcmaScriptToken};
use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::identity::SymbolAddress;
use rift_syntax::{
    ByteRange, StaticBinding, StaticBindingKind, StaticFacts, StaticMember, SyntaxSymbol,
};

use super::{SelectedFile, ordinary_private_property, written_array};
use crate::EnclosingDefinitions;

pub(super) fn array_owners<'source>(
    file: &SelectedFile<'source>,
    facts: &'source StaticFacts,
    anchors: &BTreeMap<String, SymbolAddress>,
    declarations: &BTreeMap<&'source str, Option<&'source SyntaxSymbol>>,
    callables: &EnclosingDefinitions<(ByteRange, Option<&'source SyntaxSymbol>)>,
) -> BTreeMap<ByteRange, &'source str> {
    let source = file.source;
    let assigned = facts.assignments().iter().copied().collect::<BTreeSet<_>>();
    let targets = facts
        .members()
        .iter()
        .filter(|member| assigned.contains(&member.range) && direct_member(source, member))
        .map(|member| (member.range.end, member))
        .collect::<BTreeMap<_, _>>();
    if targets.is_empty() {
        return BTreeMap::new();
    }
    let mut bindings = BTreeMap::<&str, Vec<&StaticBinding>>::new();
    for binding in facts.bindings() {
        if let Some(name) = text(source, binding.name) {
            bindings.entry(name).or_default().push(binding);
        }
    }
    let mut writes = BTreeMap::<&str, Vec<ByteRange>>::new();
    for range in &assigned {
        if let Some(name) = text(source, *range).filter(|name| bindings.contains_key(name)) {
            writes.entry(name).or_default().push(*range);
        }
    }
    let unchecked = UncheckedBindings::captured(source, facts);
    let bodies = facts
        .body_members()
        .iter()
        .map(|member| (member.member, member.body))
        .collect::<BTreeMap<_, _>>();
    let holders = facts
        .body_members()
        .iter()
        .map(|member| member.holder)
        .filter(|holder| written_array(source, *holder))
        .collect::<BTreeSet<_>>();
    holders
        .into_iter()
        .filter_map(|holder| {
            let (_, target) = targets.range(..=holder.start).next_back()?;
            let operator = text(
                source,
                ByteRange {
                    start: target.range.end,
                    end: holder.start,
                },
            )?;
            if operator.trim() != EcmaScriptToken::Equals.as_str() {
                return None;
            }
            let (_, owner) = callables.resolve(target.range.start, holder.end)?;
            let owner =
                owner.filter(|owner| owner.body_range.is_some_and(|body| body.encloses(holder)))?;
            let receiver_name = text(source, target.receiver)?;
            let receiver_bindings = bindings.get(receiver_name)?;
            let receiver_writes = writes.get(receiver_name).map(Vec::as_slice);
            if owner.syntax_element_kind == Some(EcmaScriptNodeKind::FunctionDeclaration.as_str())
                && checked_binding(owner, target.range, receiver_bindings).is_some_and(|binding| {
                    unchecked.permits(target.range, binding.scope)
                        && receiver_writes.is_none_or(|writes| {
                            !writes.iter().any(|write| binding.scope.encloses(*write))
                        })
                })
            {
                return Some((holder, owner.qualified_name.as_str()));
            }
            let receiver = *declarations
                .get(format!("{}.{receiver_name}", owner.qualified_name).as_str())?
                .as_ref()?;
            if receiver.syntax_element_kind != Some(EcmaScriptNodeKind::VariableDeclarator.as_str())
                || !anchors.contains_key(&receiver.qualified_name)
                || !checked_receiver(receiver, target.range, receiver_bindings, receiver_writes)
            {
                return None;
            }
            let receiver_body = receiver.body_range?;
            let member_name = text(source, target.member?)?;
            let declaration = *declarations
                .get(format!("{}.{member_name}", receiver.qualified_name).as_str())?
                .as_ref()?;
            (ordinary_private_property(declaration, source)
                && anchors.contains_key(&declaration.qualified_name)
                && bodies.get(&declaration.item_range) == Some(&receiver_body))
            .then_some((holder, owner.qualified_name.as_str()))
        })
        .collect()
}

/// Keeps literal owners independent of the value or member an assignment writes.
pub(super) fn local_assignment_owners<'source>(
    file: &SelectedFile<'source>,
    facts: &'source StaticFacts,
    anchors: &BTreeMap<String, SymbolAddress>,
    declarations: &BTreeMap<&'source str, Option<&'source SyntaxSymbol>>,
    callables: &EnclosingDefinitions<(ByteRange, Option<&'source SyntaxSymbol>)>,
) -> BTreeMap<ByteRange, &'source str> {
    let source = file.source;
    let writes = facts
        .assignments()
        .iter()
        .map(|&target| (target.end, target))
        .collect::<BTreeMap<_, _>>();
    if writes.is_empty() {
        return BTreeMap::new();
    }
    let direct_members = facts
        .members()
        .iter()
        .filter(|member| direct_member(source, member))
        .map(|member| (member.range, member.receiver))
        .collect::<BTreeMap<_, _>>();
    let mut bindings = BTreeMap::<&str, Vec<&StaticBinding>>::new();
    for binding in facts.bindings() {
        if let Some(name) = text(source, binding.name) {
            bindings.entry(name).or_default().push(binding);
        }
    }
    let mut local_writes = BTreeMap::<&str, BTreeMap<u64, ByteRange>>::new();
    for &target in writes.values() {
        if let Some(name) = text(source, target).filter(|name| bindings.contains_key(name)) {
            local_writes
                .entry(name)
                .or_default()
                .insert(target.start, target);
        }
    }
    let object_writes = facts
        .assigned_objects()
        .iter()
        .map(|write| (write.target, write))
        .collect::<BTreeMap<_, _>>();
    let bodies = facts
        .body_members()
        .iter()
        .map(|member| (member.holder, member.body))
        .collect::<BTreeSet<_>>();
    bodies
        .into_iter()
        .filter_map(|(holder, body)| {
            let array = written_array(source, holder);
            let start = if array { holder.start } else { body.start };
            let (_, &target) = writes.range(..=start).next_back()?;
            if (!array && (holder.start != target.start || holder.end != body.end))
                || text(
                    source,
                    ByteRange {
                        start: target.end,
                        end: start,
                    },
                )?
                .trim()
                    != EcmaScriptToken::Equals.as_str()
            {
                return None;
            }
            let receiver = if array {
                *direct_members.get(&target)?
            } else {
                target
            };
            let name = text(source, receiver)?;
            if array {
                let (_, last) = local_writes.get(name)?.range(..target.start).next_back()?;
                let written = object_writes.get(last)?;
                if !written.block.encloses(holder) || written.object.end > target.start {
                    return None;
                }
            }
            let (_, owner) = callables.resolve(target.start, holder.end)?;
            let owner =
                owner.filter(|owner| owner.body_range.is_some_and(|body| body.encloses(holder)))?;
            let declaration = declarations
                .get(format!("{}.{name}", owner.qualified_name).as_str())?
                .as_ref()?;
            (declaration.syntax_element_kind
                == Some(EcmaScriptNodeKind::VariableDeclarator.as_str())
                && anchors.contains_key(&declaration.qualified_name)
                && checked_receiver(declaration, target, bindings.get(name)?, None))
            .then_some((body, owner.qualified_name.as_str()))
        })
        .collect()
}

/// Captured scopes and writes that can prevent checks of a written function binding.
pub(super) struct UncheckedBindings {
    scopes: BTreeSet<ByteRange>,
    escaped_writes: BTreeSet<ByteRange>,
}

impl UncheckedBindings {
    pub(super) fn captured(source: &str, facts: &StaticFacts) -> Self {
        // Binding names preserve their source spelling. An escaped binding or write
        // can change the name in scope even when its written spelling differs.
        let escaped = |range| text(source, range).is_some_and(|name| name.contains("\\u"));
        let scopes = facts
            .unsupported_bindings()
            .iter()
            .copied()
            .chain(
                facts
                    .bindings()
                    .iter()
                    .filter_map(|binding| escaped(binding.name).then_some(binding.scope)),
            )
            .collect();
        let mut escaped_writes = facts
            .assignments()
            .iter()
            .copied()
            .filter(|&range| escaped(range))
            .collect::<BTreeSet<_>>();
        if !escaped_writes.is_empty() {
            for member in facts.members() {
                escaped_writes.remove(&member.range);
            }
        }
        Self {
            scopes,
            escaped_writes,
        }
    }

    pub(super) fn permits(&self, site: ByteRange, scope: ByteRange) -> bool {
        !self.scopes.iter().any(|unchecked| unchecked.encloses(site))
            && !self
                .escaped_writes
                .iter()
                .any(|write| scope.encloses(*write))
    }
}

fn direct_member(source: &str, member: &StaticMember) -> bool {
    let Some(name) = member.member else {
        return false;
    };
    member.range.start == member.receiver.start
        && member.range.end == name.end
        && text(
            source,
            ByteRange {
                start: member.receiver.end,
                end: name.start,
            },
        )
        .is_some_and(|separator| separator.trim() == EcmaScriptNodeKind::Dot.as_str())
}

fn checked_receiver(
    declaration: &SyntaxSymbol,
    site: ByteRange,
    bindings: &[&StaticBinding],
    writes: Option<&[ByteRange]>,
) -> bool {
    declaration.item_range.end <= site.start
        && checked_binding(declaration, site, bindings).is_some_and(|binding| {
            writes.is_none_or(|writes| {
                !writes
                    .iter()
                    .any(|write| binding.scope.encloses(*write) && write.start < site.start)
            })
        })
}

fn checked_binding<'bindings>(
    declaration: &SyntaxSymbol,
    site: ByteRange,
    bindings: &[&'bindings StaticBinding],
) -> Option<&'bindings StaticBinding> {
    let prevailing = bindings
        .iter()
        .copied()
        .filter(|binding| binding.scope.encloses(site))
        .min_by_key(|binding| binding.scope.end - binding.scope.start)?;
    (prevailing.kind == StaticBindingKind::Local
        && declaration.name_range == Some(prevailing.name)
        && prevailing.available_from <= site.start
        && !bindings
            .iter()
            .any(|other| other.name != prevailing.name && other.scope == prevailing.scope))
    .then_some(prevailing)
}

fn text(source: &str, range: ByteRange) -> Option<&str> {
    source.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
}
