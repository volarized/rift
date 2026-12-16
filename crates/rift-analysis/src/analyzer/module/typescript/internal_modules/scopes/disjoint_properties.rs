//! Module declarations and object keys that share a spelling.

use rift_protocol::language::ShippedLanguage;
use rift_syntax::{EcmaScriptNodeKind, EcmaScriptSymbolKind, EcmaScriptWellKnownName};
use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::identity::SymbolAddress;
use rift_syntax::{
    ByteRange, JavaScriptSyntaxProvider, ScopedIdentityAnchors, StaticBindingKind, StaticFacts,
    SyntaxSymbol,
};

use super::{
    FileScopes, SelectedFile, binding_name, conflicting_assignment_name, literal_property_identity,
    local_group_identity, ordinary_private_property, unique_declarations,
};

impl<'source> FileScopes<'source> {
    /// Places written object keys independently of the lexical bindings their arrows read.
    pub(in crate::analyzer::module::typescript::internal_modules) fn place_module_arrow_properties(
        &self,
        file: &SelectedFile<'source>,
        repeated: &BTreeSet<&str>,
        anchors: &BTreeMap<String, SymbolAddress>,
        placed: &mut ScopedIdentityAnchors,
    ) {
        if repeated.is_empty()
            || ShippedLanguage::of(file.syntax.language()) != Some(ShippedLanguage::JavaScript)
            || file.syntax.has_errors()
            || file.syntax.left_out_declaration_count() != 0
        {
            return;
        }
        let mut properties = BTreeMap::new();
        for symbol in file.syntax.symbols() {
            let name = symbol.qualified_name.as_str();
            let Some(member) = self.body_members.get(&symbol.item_range) else {
                continue;
            };
            if repeated.contains(name)
                && anchors.contains_key(name)
                && symbol.container.is_none()
                && ordinary_private_property(symbol, file.source)
            {
                properties
                    .entry((member.body, name))
                    .and_modify(|prior| *prior = None)
                    .or_insert(Some(symbol));
            }
        }
        let selected = properties
            .values()
            .flatten()
            .filter(|symbol| {
                !placed
                    .get(&symbol.qualified_name)
                    .is_some_and(|group| group.contains_key(&symbol.declaration_ordinal))
            })
            .map(|symbol| symbol.item_range)
            .collect();
        let checked = JavaScriptSyntaxProvider::module_arrow_argument_properties(
            file.source,
            file.syntax.syntax_limits().unwrap_or_default(),
            &selected,
        );
        if checked.is_empty() {
            return;
        }
        let mut occupied = anchors
            .values()
            .chain(placed.values().flat_map(BTreeMap::values))
            .cloned()
            .collect::<BTreeSet<_>>();
        for property in properties.into_values().flatten() {
            let ordinal = property.declaration_ordinal;
            let name = &property.qualified_name;
            if checked.contains(&property.item_range)
                && let Some(identity) = anchors
                    .get(name)
                    .and_then(|id| local_group_identity(id, ordinal))
                && occupied.insert(identity.clone())
            {
                placed
                    .entry(name.clone())
                    .or_default()
                    .insert(ordinal, identity);
            }
        }
    }

    /// Keeps a checked lexical declaration and its class members at their written ordinals.
    pub(in crate::analyzer::module::typescript::internal_modules) fn place_disjoint_module_bindings(
        &self,
        file: &SelectedFile<'source>,
        repeated: &BTreeSet<&str>,
        anchors: &BTreeMap<String, SymbolAddress>,
        placed: &mut ScopedIdentityAnchors,
    ) {
        let Some(facts) = file.syntax.static_facts().filter(|_| {
            !repeated.is_empty()
                && (ShippedLanguage::of(file.syntax.language())
                    == Some(ShippedLanguage::JavaScript))
                && !file.syntax.has_errors()
                && file.syntax.left_out_declaration_count() == 0
        }) else {
            return;
        };
        let symbols = file.syntax.symbols();
        let mut groups = BTreeMap::<&str, Vec<_>>::new();
        for symbol in symbols {
            let name = symbol.qualified_name.as_str();
            if repeated.contains(name) && anchors.contains_key(name) && !placed.contains_key(name) {
                groups.entry(name).or_default().push(symbol);
            }
        }
        let written = facts
            .assignments()
            .iter()
            .filter_map(|&range| binding_name(file.source, range))
            .collect::<BTreeSet<_>>();
        let bound = facts
            .bindings()
            .iter()
            .filter(|binding| {
                binding.scope == self.source
                    && matches!(
                        binding.kind,
                        StaticBindingKind::Local | StaticBindingKind::JavaScriptClassValue { .. }
                    )
            })
            .map(|binding| binding.name)
            .collect::<BTreeSet<_>>();
        let candidates = groups
            .into_iter()
            .filter_map(|(name, group)| {
                if written.contains(name) {
                    return None;
                }
                self.disjoint_group(&group, &bound)
                    .map(|(binding, properties)| (name, binding, properties))
            })
            .collect::<Vec<_>>();
        let selected = candidates
            .iter()
            .flat_map(|(_, _, properties)| properties.iter().copied())
            .collect::<BTreeSet<_>>();
        let checked = JavaScriptSyntaxProvider::module_disjoint_object_members(
            file.source,
            file.syntax.syntax_limits().unwrap_or_default(),
            &selected,
        );
        let mut classes = BTreeMap::new();
        let mut restored = BTreeMap::new();
        for (name, binding, properties) in candidates {
            if !properties.iter().all(|range| checked.contains(range)) {
                continue;
            }
            let Some(id) = anchors.get(name) else {
                continue;
            };
            placed.insert(
                name.to_owned(),
                BTreeMap::from([(binding.declaration_ordinal, id.clone())]),
            );
            if binding.syntax_element_kind == Some(EcmaScriptNodeKind::ClassDeclaration.as_str()) {
                classes.insert(name, binding.item_range);
            } else {
                restored.insert(name, binding);
            }
        }
        self.place_disjoint_class_members(symbols, &classes, repeated, anchors, placed);
        self.place_disjoint_children(file, facts, restored, repeated, anchors, placed);
    }

    fn place_disjoint_children(
        &self,
        file: &SelectedFile<'source>,
        facts: &'source StaticFacts,
        restored: BTreeMap<&'source str, &'source SyntaxSymbol>,
        repeated: &BTreeSet<&str>,
        anchors: &BTreeMap<String, SymbolAddress>,
        placed: &mut ScopedIdentityAnchors,
    ) {
        let module = facts.has_javascript_module_statement();
        let commonjs = std::path::Path::new(file.path.as_str())
            .extension()
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case(&rift_syntax::EcmaScriptExtension::Cjs.as_str()[1..])
            });
        if !restored.is_empty() && (module || commonjs) {
            let retained_anchors = anchors
                .iter()
                .filter(|(name, _)| !conflicting_assignment_name(name, repeated))
                .map(|(name, id)| (name.clone(), id.clone()))
                .collect();
            let fallback = self.unplaced_lexical_bindings(file, &retained_anchors, placed);
            if module {
                self.place_restored_argument_members(
                    file, facts, &restored, anchors, &fallback, placed,
                );
            }
            if commonjs {
                self.place_disjoint_owned_declarations(
                    file, facts, restored, anchors, &fallback, placed,
                );
            }
        }
    }

    fn disjoint_group<'symbol>(
        &self,
        group: &[&'symbol SyntaxSymbol],
        bound: &BTreeSet<ByteRange>,
    ) -> Option<(&'symbol SyntaxSymbol, Vec<ByteRange>)> {
        let mut owner = None;
        let mut properties = BTreeMap::new();
        for &symbol in group {
            if symbol.container.is_some() {
                return None;
            }
            let kind = symbol.syntax_element_kind?;
            match EcmaScriptNodeKind::parse(kind) {
                Some(
                    EcmaScriptNodeKind::ClassDeclaration
                    | EcmaScriptNodeKind::FunctionDeclaration
                    | EcmaScriptNodeKind::VariableDeclarator,
                ) if bound.contains(&symbol.name_range?)
                    && !symbol.is_ecmascript_package_binding() =>
                {
                    if owner.replace(symbol).is_some() {
                        return None;
                    }
                }
                Some(
                    EcmaScriptNodeKind::MethodDefinition
                    | EcmaScriptNodeKind::Pair
                    | EcmaScriptNodeKind::ShorthandPropertyIdentifier,
                ) if self.body_members.contains_key(&symbol.item_range) => {
                    if properties.insert(kind, symbol.item_range).is_some() {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        (!properties.is_empty()).then_some((owner?, properties.into_values().collect()))
    }

    fn place_disjoint_owned_declarations(
        &self,
        file: &SelectedFile<'source>,
        facts: &StaticFacts,
        roots: BTreeMap<&'source str, &'source SyntaxSymbol>,
        anchors: &BTreeMap<String, SymbolAddress>,
        fallback: &ScopedIdentityAnchors,
        placed: &mut ScopedIdentityAnchors,
    ) {
        let symbols = file.syntax.symbols();
        let unique = unique_declarations(symbols);
        let bindings = facts
            .bindings()
            .iter()
            .map(|binding| binding.name)
            .collect::<BTreeSet<_>>();
        let mut owners = roots
            .into_iter()
            .filter_map(|(name, symbol)| Some((name, (symbol, anchors.get(name)?.clone()))))
            .collect::<BTreeMap<_, _>>();
        // The syntax facts visit a written declaration before the declarations in its body.
        for symbol in symbols {
            let name = symbol.qualified_name.as_str();
            let Some((parent, parent_id)) = symbol
                .container
                .as_deref()
                .and_then(|name| owners.get(name))
            else {
                continue;
            };
            if !unique.get(name).is_some_and(Option::is_some)
                || placed.contains_key(name)
                || !anchors.contains_key(name)
                || !parent.item_range.encloses(symbol.item_range)
                || !self.disjoint_child(file.source, parent, symbol, &bindings)
            {
                continue;
            }
            let identity = if let Some(id) = fallback
                .get(name)
                .and_then(|ids| ids.get(&symbol.declaration_ordinal))
            {
                Some(id.clone())
            } else if symbol.kind == EcmaScriptSymbolKind::Property.as_str() {
                SymbolAddress::parse(parent_id.as_str())
                    .ok()
                    .and_then(|identity| literal_property_identity(&identity, &symbol.name))
            } else {
                anchors.get(name).cloned()
            };
            let Some(identity) = identity else {
                continue;
            };
            placed.insert(
                name.to_owned(),
                BTreeMap::from([(symbol.declaration_ordinal, identity.clone())]),
            );
            owners.insert(name, (symbol, identity));
        }
    }

    fn disjoint_child(
        &self,
        source: &str,
        parent: &SyntaxSymbol,
        symbol: &SyntaxSymbol,
        bindings: &BTreeSet<ByteRange>,
    ) -> bool {
        if symbol.syntax_element_kind.is_some_and(|kind| {
            EcmaScriptNodeKind::FunctionDeclaration.matches(kind)
                || EcmaScriptNodeKind::VariableDeclarator.matches(kind)
                || EcmaScriptNodeKind::Identifier.matches(kind)
                || EcmaScriptNodeKind::ShorthandPropertyIdentifierPattern.matches(kind)
        }) && symbol
            .name_range
            .is_some_and(|name| bindings.contains(&name))
        {
            return !symbol.is_ecmascript_package_binding();
        }
        if !ordinary_private_property(symbol, source) {
            return false;
        }
        self.body_members
            .get(&symbol.item_range)
            .is_some_and(|member| {
                parent.body_range == Some(member.body) && parent.item_range == member.holder
            })
    }

    fn place_disjoint_class_members(
        &self,
        symbols: &[SyntaxSymbol],
        classes: &BTreeMap<&str, ByteRange>,
        repeated: &BTreeSet<&str>,
        anchors: &BTreeMap<String, SymbolAddress>,
        placed: &mut ScopedIdentityAnchors,
    ) {
        for symbol in symbols {
            let Some(class) = symbol
                .container
                .as_deref()
                .and_then(|name| classes.get(name).copied())
            else {
                continue;
            };
            let name = &symbol.qualified_name;
            let member = symbol.kind == EcmaScriptWellKnownName::Constructor.as_str()
                && symbol.syntax_element_kind
                    == Some(EcmaScriptNodeKind::MethodDefinition.as_str())
                || symbol.name_range.is_some()
                    && !symbol.name.starts_with('[')
                    && symbol.syntax_element_kind.is_some_and(|kind| {
                        EcmaScriptNodeKind::MethodDefinition.matches(kind)
                            || EcmaScriptNodeKind::FieldDefinition.matches(kind)
                    });
            if member
                && !repeated.contains(name.as_str())
                && !placed.contains_key(name)
                && self
                    .body_members
                    .get(&symbol.item_range)
                    .is_some_and(|row| row.body == class)
                && let Some(id) = anchors.get(name)
            {
                placed.insert(
                    name.clone(),
                    BTreeMap::from([(symbol.declaration_ordinal, id.clone())]),
                );
            }
        }
    }
}
