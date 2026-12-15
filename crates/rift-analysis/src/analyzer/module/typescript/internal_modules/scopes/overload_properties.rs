//! Repeated properties of the inline object types of distinct overload parameters.

use super::{
    BTreeMap, BTreeSet, ByteRange, FileScopes, Scope, ScopedIdentityAnchors, SelectedFile,
    SymbolAddress, SyntaxSymbol, conflicting_assignment_name, local_group_identity,
};
use crate::analyzer::module::typescript::assignment_name_is_literal;
use rift_protocol::language::ShippedLanguage;
use rift_syntax::{EcmaScriptNodeKind, EcmaScriptSymbolKind};

impl<'source> FileScopes<'source> {
    pub(in crate::analyzer::module::typescript::internal_modules) fn withheld_overload_properties(
        &self,
        file: &SelectedFile<'source>,
        withheld: &BTreeSet<&str>,
        anchors: &BTreeMap<String, SymbolAddress>,
        earlier: &ScopedIdentityAnchors,
    ) -> ScopedIdentityAnchors {
        let Some(facts) = file.syntax.static_facts().filter(|_| {
            !withheld.is_empty()
                && ShippedLanguage::of(file.syntax.language())
                    .is_some_and(ShippedLanguage::is_typescript)
                && crate::static_resolution::is_declaration_file(file.path.as_str())
                && !file.syntax.has_errors()
                && file.syntax.left_out_declaration_count() == 0
        }) else {
            return BTreeMap::new();
        };
        let mut groups = BTreeMap::<&str, Vec<&SyntaxSymbol>>::new();
        let mut signatures = BTreeMap::new();
        let mut overload_parameters = BTreeMap::new();
        let mut competing = BTreeSet::new();
        for symbol in file.syntax.symbols() {
            let name = symbol.qualified_name.as_str();
            if withheld.contains(name) && anchors.contains_key(name) && !earlier.contains_key(name)
            {
                groups.entry(name).or_default().push(symbol);
            } else if symbol.syntax_element_kind
                == Some(EcmaScriptNodeKind::FunctionSignature.as_str())
                && symbol.container.is_none()
                && anchors.contains_key(name)
                && !conflicting_assignment_name(name, withheld)
            {
                signatures.insert(symbol.item_range, symbol);
            } else if symbol.is_ecmascript_overload_parameter()
                && let Some(range) = symbol.name_range
            {
                overload_parameters.insert(range, symbol);
            } else if symbol.container.is_none() {
                competing.insert(name);
            }
        }
        let parameters = facts
            .parameters()
            .iter()
            .filter_map(|parameter| {
                let signature = *signatures.get(&parameter.function)?;
                let captured = overload_parameters.get(&parameter.name)?;
                (parameter.owner == signature.name_range
                    && !competing.contains(signature.qualified_name.as_str())
                    && captured.container.as_deref() == Some(signature.qualified_name.as_str()))
                .then_some((parameter.name.start, (parameter.name, signature)))
            })
            .collect::<BTreeMap<_, _>>();
        if parameters.is_empty() {
            return BTreeMap::new();
        }
        let mut occupied = anchors
            .values()
            .chain(earlier.values().flat_map(BTreeMap::values))
            .cloned()
            .collect::<BTreeSet<_>>();
        groups
            .into_iter()
            .filter_map(|(name, members)| {
                let original = anchors.get(name)?;
                let mut owners = BTreeSet::new();
                let placed = members
                    .into_iter()
                    .map(|member| {
                        let owner = self.inline_overload_owner(file, member, &parameters)?;
                        let identity = local_group_identity(original, member.declaration_ordinal)?;
                        (owners.insert(owner) && !occupied.contains(&identity))
                            .then_some((member.declaration_ordinal, identity))
                    })
                    .collect::<Option<BTreeMap<_, _>>>()?;
                if owners.len() < 2 {
                    return None;
                }
                occupied.extend(placed.values().cloned());
                Some((name.to_owned(), placed))
            })
            .collect()
    }

    fn inline_overload_owner(
        &self,
        file: &SelectedFile<'source>,
        member: &SyntaxSymbol,
        parameters: &BTreeMap<u64, (ByteRange, &SyntaxSymbol)>,
    ) -> Option<ByteRange> {
        let body = self.body_members.get(&member.item_range)?;
        let (parameter, signature) = parameters.get(&body.holder.start)?;
        (member.kind == EcmaScriptSymbolKind::Property.as_str()
            && member.syntax_element_kind == Some(EcmaScriptNodeKind::PropertySignature.as_str())
            && !member.name.starts_with('[')
            && assignment_name_is_literal(member, file.source)
            && member.container.as_deref() == Some(signature.qualified_name.as_str())
            && self.of(member, file) == Scope::Body(body.body, false)
            && signature.item_range.encloses(body.holder)
            && body.holder.encloses(*parameter)
            && parameter.end < body.body.start
            && body.holder.encloses(body.body)
            && body.body.encloses(member.item_range))
        .then_some(signature.item_range)
    }
}
