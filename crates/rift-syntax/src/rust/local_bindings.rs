//! Simple initialized names and parameters that an authored Rust function binds.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::ReferenceRole;
use tree_sitter::Node;

use crate::extract::Visited;
use crate::static_analysis::{StaticBindingKind, StaticFacts, StaticReference};
use crate::{
    ByteRange, RustGrammarSyntaxKind as K, RustKeyword, RustSymbolKind, SyntaxElement, SyntaxSymbol,
};

use super::RustGrammarField;

/// The physical identifier of a supported let statement or value parameter.
pub(super) fn pattern(item: Node<'_>) -> Option<Node<'_>> {
    if item.has_error() {
        return None;
    }
    if item.kind_id() == K::ShorthandFieldIdentifier.id() || item.kind_id() == K::Identifier.id() {
        return Some(item);
    }
    if matches!(
        K::from_id(item.kind_id()),
        Some(K::TypeParameter | K::LifetimeParameter | K::ConstParameter)
    ) {
        return item.child_by_field_name("name");
    }
    if let Some(receiver) = receiver(item) {
        return Some(receiver);
    }
    let pattern = item.child_by_field_name("pattern")?;
    let eligible = match K::from_id(item.kind_id()) {
        Some(K::Parameter) => true,
        Some(K::LetDeclaration) => {
            item.child_by_field_name("value")?.kind_id() != K::ClosureExpression.id()
        }
        _ => false,
    };
    (eligible && pattern.kind_id() == K::Identifier.id()).then_some(pattern)
}

/// Or-pattern alternatives share the bindings written by their first alternative.
pub(crate) fn first_alternative(pattern: Node<'_>) -> Option<Node<'_>> {
    pattern
        .named_children(&mut pattern.walk())
        .find(|child| !child.is_extra())
}

/// A destructured name uses the pattern facts for availability and lexical scope.
pub(super) fn pattern_name<'source>(
    visited: Visited<'_, '_>,
    source: &'source str,
) -> Option<&'source str> {
    let mut pattern = visited;
    let mut parent = pattern.parent()?;
    let mut composite = false;
    loop {
        match parent.syntax_element().kind_id() {
            kind if kind == K::TuplePattern.id() || kind == K::SlicePattern.id() => {
                composite = true;
            }
            kind if kind == K::OrPattern.id() => {
                if first_alternative(parent.syntax_element()) != Some(pattern.syntax_element()) {
                    return None;
                }
                composite = true;
            }
            kind if kind == K::RefPattern.id()
                || kind == K::MutPattern.id()
                || kind == K::ReferencePattern.id()
                || kind == K::CapturedPattern.id() => {}
            kind if (kind == K::TupleStructPattern.id() || kind == K::StructPattern.id())
                && parent
                    .syntax_element()
                    .child_by_field_name(RustGrammarField::Type.as_str())
                    != Some(pattern.syntax_element()) =>
            {
                composite = true;
            }
            kind if kind == K::FieldPattern.id()
                && parent
                    .syntax_element()
                    .child_by_field_name(RustGrammarField::Pattern.as_str())
                    == Some(pattern.syntax_element()) => {}
            _ => break,
        }
        pattern = parent;
        parent = pattern.parent()?;
    }
    if !composite
        && !matches!(
            K::from_id(parent.syntax_element().kind_id()),
            Some(K::MatchPattern | K::LetCondition)
        )
    {
        return None;
    }
    let name = source.get(visited.syntax_element().byte_range())?;
    if !plain_name(name) {
        return None;
    }
    let item = parent.syntax_element();
    if item.has_error() {
        return None;
    }
    match K::from_id(item.kind_id()) {
        Some(K::LetDeclaration | K::LetCondition | K::Parameter | K::ForExpression)
            if item.child_by_field_name(RustGrammarField::Pattern.as_str())
                == Some(pattern.syntax_element()) => {}
        Some(K::ClosureParameters) => {}
        // The match wrapper's pattern is an unnamed child in the Rust grammar.
        Some(K::MatchPattern)
            if parent
                .parent()
                .is_some_and(|arm| arm.syntax_element().kind_id() == K::MatchArm.id()) => {}
        _ => return None,
    }
    let mut ancestor = Some(parent);
    while let Some(outer) = ancestor {
        match K::from_id(outer.syntax_element().kind_id()) {
            Some(K::FunctionItem) => return Some(name),
            Some(K::AsyncBlock | K::ConstBlock | K::ConstItem | K::StaticItem) => return None,
            _ => ancestor = outer.parent(),
        }
    }
    None
}

/// The written `self` token, including the token in a typed receiver.
pub(super) fn receiver(item: Node<'_>) -> Option<Node<'_>> {
    match K::from_id(item.kind_id()) {
        Some(K::SelfParameter) => item
            .named_children(&mut item.walk())
            .find(|child| child.kind_id() == K::SelfValue.id()),
        Some(K::Parameter) => item
            .child_by_field_name("pattern")
            .filter(|pattern| pattern.kind_id() == K::SelfValue.id()),
        _ => None,
    }
}

fn generic_kind(kind: &str) -> bool {
    RustSymbolKind::TypeParameter.matches(kind)
        || RustSymbolKind::LifetimeParameter.matches(kind)
        || RustSymbolKind::ConstParameter.matches(kind)
}

/// The physical name in the generic parameter list of an authored item.
pub(super) fn generic_name<'source>(
    visited: Visited<'_, '_>,
    source: &'source str,
) -> Option<&'source str> {
    let parameters = visited.parent()?;
    let owner = parameters.parent()?.syntax_element();
    if parameters.syntax_element().kind_id() != K::TypeParameters.id()
        || !matches!(
            K::from_id(owner.kind_id()),
            Some(
                K::FunctionItem
                    | K::FunctionSignatureItem
                    | K::ImplItem
                    | K::StructItem
                    | K::EnumItem
                    | K::UnionItem
                    | K::TraitItem
                    | K::TypeItem
                    | K::AssociatedType
            )
        )
    {
        return None;
    }
    let name = source.get(pattern(visited.syntax_element())?.byte_range())?;
    rift_core::is_portable_name(name).then_some(name)
}

/// A shorthand field in a checked binding position of a named function.
pub(super) fn shorthand_name<'source>(
    visited: Visited<'_, '_>,
    source: &'source str,
) -> Option<&'source str> {
    let item = visited.syntax_element();
    let name = source.get(pattern(item)?.byte_range())?;
    if !plain_name(name) || visited.parent()?.syntax_element().kind_id() != K::FieldPattern.id() {
        return None;
    }
    let mut inner = visited.parent()?;
    let mut ancestor = inner.parent();
    let mut binding = false;
    while let Some(outer) = ancestor {
        match K::from_id(outer.syntax_element().kind_id()) {
            Some(
                K::LetDeclaration | K::LetCondition | K::Parameter | K::MatchArm | K::ForExpression,
            ) => binding = true,
            Some(K::OrPattern)
                if first_alternative(outer.syntax_element()) != Some(inner.syntax_element()) =>
            {
                return None;
            }
            Some(K::FunctionItem) => return binding.then_some(name),
            Some(
                K::MacroInvocation
                | K::ClosureExpression
                | K::AsyncBlock
                | K::ConstBlock
                | K::ConstItem
                | K::StaticItem,
            ) => return None,
            _ => {}
        }
        inner = outer;
        ancestor = outer.parent();
    }
    None
}

/// A plain authored function parameter or a method's receiver.
pub(super) fn parameter_name<'source>(
    visited: Visited<'_, '_>,
    source: &'source str,
) -> Option<&'source str> {
    let parameters = visited.parent()?;
    let function = parameters.parent()?;
    if parameters.syntax_element().kind_id() != K::Parameters.id() {
        return None;
    }
    let item = visited.syntax_element();
    let name = source.get(pattern(item)?.byte_range())?;
    if receiver(item).is_some() {
        let list = function.parent()?;
        return (matches!(
            K::from_id(function.syntax_element().kind_id()),
            Some(K::FunctionItem | K::FunctionSignatureItem)
        ) && list.syntax_element().kind_id() == K::DeclarationList.id()
            && matches!(
                K::from_id(list.parent()?.syntax_element().kind_id()),
                Some(K::ImplItem | K::TraitItem)
            ))
        .then_some(name);
    }
    if function.syntax_element().kind_id() != K::FunctionItem.id() {
        return None;
    }
    plain_name(name).then_some(name)
}

/// Whether this let writes a mutable binding rather than a named pattern path.
pub(crate) fn explicit_mut(item: Node<'_>) -> bool {
    item.kind_id() == K::LetDeclaration.id()
        && item
            .named_children(&mut item.walk())
            .any(|child| child.kind_id() == K::MutableSpecifier.id())
}

/// An initialized, plain binding in a named function, outside other bodies.
pub(super) fn name<'source>(
    visited: Visited<'_, '_>,
    source: &'source str,
) -> Option<&'source str> {
    let pattern = pattern(visited.syntax_element())?;
    if visited.parent()?.syntax_element().kind_id() != K::Block.id() {
        return None;
    }
    let name = source.get(pattern.byte_range())?;
    if !plain_name(name) {
        return None;
    }
    let mut ancestor = visited.parent();
    while let Some(outer) = ancestor {
        match K::from_id(outer.syntax_element().kind_id()) {
            Some(K::FunctionItem) => return Some(name),
            Some(
                K::AsyncBlock | K::ClosureExpression | K::ConstBlock | K::ConstItem | K::StaticItem,
            ) => {
                return None;
            }
            _ => ancestor = outer.parent(),
        }
    }
    None
}

/// The presently collected spelling class has no raw identifiers or prelude variant names.
pub(crate) fn plain_name(name: &str) -> bool {
    !RustKeyword::Placeholder.matches(name)
        && name
            .as_bytes()
            .first()
            .is_some_and(|first| first.is_ascii_lowercase() || *first == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// Ordinal category of declarations that a written `mut` establishes in an opaque scope.
const EXPLICIT: &str = "explicit";

impl SyntaxSymbol {
    /// The path component of this plain local as the `ordinal`th explicit declaration
    /// of its name in its owner: the one it has in a file that holds the macro hazard.
    #[must_use]
    pub fn rust_explicit_local_component(&self, ordinal: usize) -> Option<String> {
        (RustSymbolKind::LocalBinding.matches(self.kind) && plain_name(&self.name))
            .then(|| format!("{}#{EXPLICIT}{ordinal}", self.name))
    }

    /// Whether this is a source-local Rust binding candidate.
    #[must_use]
    pub fn is_rust_local_binding(&self) -> bool {
        RustSymbolKind::LocalBinding.matches(self.kind)
            || RustSymbolKind::ParameterBinding.matches(self.kind)
            || RustSymbolKind::ExplicitLocalBinding.matches(self.kind)
            || RustSymbolKind::ShorthandBinding.matches(self.kind)
            || self.is_rust_generic_parameter()
    }

    /// Whether this source-local Rust binding is a parameter.
    #[must_use]
    pub fn is_rust_parameter_binding(&self) -> bool {
        RustSymbolKind::ParameterBinding.matches(self.kind)
    }

    /// Whether this is a method's reserved receiver parameter.
    #[must_use]
    pub fn is_rust_receiver_binding(&self) -> bool {
        self.is_rust_parameter_binding() && RustKeyword::SelfValue.matches(&self.name)
    }

    /// Whether this is a source-local Rust type, lifetime or const parameter.
    #[must_use]
    pub fn is_rust_generic_parameter(&self) -> bool {
        generic_kind(self.kind)
    }

    /// Whether the written modifier establishes a declaration in an opaque scope.
    #[must_use]
    pub fn is_rust_explicit_local_binding(&self) -> bool {
        RustSymbolKind::ExplicitLocalBinding.matches(self.kind)
    }

    /// Whether this declaration is a shorthand struct field binding.
    #[must_use]
    pub fn is_rust_shorthand_binding(&self) -> bool {
        RustSymbolKind::ShorthandBinding.matches(self.kind)
    }

    /// The generated last path component of a physical Rust lexical binding.
    #[must_use]
    pub fn rust_local_binding_component(&self) -> Option<&str> {
        if !self.is_rust_local_binding() {
            return None;
        }
        let (owner, component) = self.qualified_name.rsplit_once("::")?;
        let (name, ordinal) = component.rsplit_once('#')?;
        let ordinal = if self.is_rust_explicit_local_binding() {
            ordinal.strip_prefix(EXPLICIT)?
        } else if self.is_rust_shorthand_binding() {
            ordinal.strip_prefix("shorthand")?
        } else if self.is_rust_generic_parameter() {
            ordinal.strip_prefix("generic")?
        } else if self.is_rust_parameter_binding() {
            ordinal.strip_prefix("parameter")?
        } else {
            ordinal
        };
        (self.container.as_deref() == Some(owner)
            && name == self.name
            && (self.is_rust_generic_parameter() || plain_name(name))
            && ordinal
                .parse::<usize>()
                .is_ok_and(|value| value.to_string() == ordinal))
        .then_some(component)
    }
}

/// A syntactic name can instead be a path pattern if scope makes an item visible.
pub(super) fn prepare(
    source: &str,
    elements: &[SyntaxElement],
    symbols: &mut Vec<SyntaxSymbol>,
    facts: &mut StaticFacts,
    has_errors: bool,
) {
    if !symbols.iter().any(SyntaxSymbol::is_rust_local_binding) {
        return;
    }
    let opaque_file = !facts.rust_root_macro_calls().is_empty();
    // An empty set does not allocate; files without glob imports pay nothing.
    let glob_scopes = facts
        .rust_uses()
        .iter()
        .filter(|import| import.glob)
        .map(|import| import.scope)
        .collect::<BTreeSet<_>>();
    let established_explicit = opaque_file
        || !glob_scopes.is_empty()
        || !facts.unsupported_bindings().is_empty()
        || !facts.rust_textual_macro_calls().is_empty()
        || facts
            .rust_macro_barriers()
            .iter()
            .any(|barrier| barrier.expands);
    let scopes = (!opaque_file)
        .then(|| opaque_macro_scopes(elements, symbols, facts, has_errors))
        .flatten();
    // This file or another one of the crate can replace these attributes; the crate
    // applies both to the attribute's own scope.
    let replaceable = !established_explicit
        && facts
            .rust_macro_barriers()
            .iter()
            .any(|barrier| barrier.prelude.intersects(crate::RustPreludeMacros::ALL));
    let mut mutable = Vec::new();
    let mut pending = scopes.iter().flatten().peekable();
    let mut opaque_end = 0;
    symbols.retain_mut(|symbol| {
        if !symbol.is_rust_local_binding() {
            return true;
        }
        while let Some(scope) = pending.next_if(|scope| scope.start <= symbol.item_range.start) {
            opaque_end = opaque_end.max(scope.end);
        }
        if scopes.is_none()
            || symbol.item_range.end <= opaque_end
            || (!glob_scopes.is_empty() && glob_scope(symbol, elements, &glob_scopes))
        {
            return symbol.is_rust_receiver_binding()
                || symbol.is_rust_generic_parameter()
                || symbol.is_rust_explicit_local_binding();
        }
        if replaceable && symbol.is_rust_explicit_local_binding() {
            mutable.push(symbol.item_range);
        }
        true
    });
    facts.set_rust_mutable_locals(mutable);
    if symbols.iter().any(SyntaxSymbol::is_rust_local_binding) {
        prepare_bindings(
            source,
            elements,
            symbols,
            facts,
            scopes.is_none(),
            established_explicit,
        );
    }
}

/// Imports are visible through lexical blocks, but never through a module boundary.
/// Follow existing parent indices from the symbol's innermost element; each step is
/// one set lookup, so the check stays independent of the file's import count.
fn glob_scope(
    symbol: &SyntaxSymbol,
    elements: &[SyntaxElement],
    glob_scopes: &BTreeSet<crate::document::ScopeRange>,
) -> bool {
    let Some(index) = elements
        .partition_point(|element| element.range.start <= symbol.item_range.start)
        .checked_sub(1)
    else {
        return true;
    };
    let mut current = elements.get(index);
    while let Some(element) = current {
        if !element.range.encloses(symbol.item_range) {
            // A preceding sibling's subtree; its module boundaries do not hold the symbol.
            current = element.parent.and_then(|parent| elements.get(parent));
            continue;
        }
        if K::SourceFile.matches(element.kind) {
            return glob_scopes.contains(&crate::document::ScopeRange::File);
        }
        if glob_scopes.contains(&crate::document::ScopeRange::Inner(element.range)) {
            return true;
        }
        if K::SourceFile.matches(element.kind)
            || (K::DeclarationList.matches(element.kind)
                && element
                    .parent
                    .and_then(|parent| elements.get(parent))
                    .is_some_and(|parent| K::ModItem.matches(parent.kind)))
        {
            return false;
        }
        current = element.parent.and_then(|parent| elements.get(parent));
    }
    true
}

/// Finds the enclosing callable of each opaque operation. A file-level or
/// otherwise unproved scope keeps the file-wide restriction.
fn opaque_macro_scopes(
    elements: &[SyntaxElement],
    symbols: &[SyntaxSymbol],
    facts: &StaticFacts,
    has_errors: bool,
) -> Option<Vec<ByteRange>> {
    let mut hazards = facts
        .rust_textual_macro_calls()
        .iter()
        .map(|call| call.range)
        .collect::<BTreeSet<_>>();
    // The same occurrence can also be recorded as a possible binding. Other
    // unsupported patterns retain the file-wide guard.
    if facts
        .unsupported_bindings()
        .iter()
        .any(|range| !hazards.contains(range))
    {
        return None;
    }
    // Module loading changes only the textual macro scope, whose calls are hazards above.
    // An expanding item at file level has no enclosing callable.
    for barrier in facts
        .rust_macro_barriers()
        .iter()
        .filter(|barrier| barrier.expands)
    {
        match barrier.scope {
            crate::document::ScopeRange::File => return None,
            crate::document::ScopeRange::Inner(range) => {
                hazards.insert(range);
            }
        }
    }
    if hazards.is_empty() {
        return Some(Vec::new());
    }
    if has_errors {
        return None;
    }
    let callables = symbols
        .iter()
        .filter(|symbol| {
            symbol
                .syntax_element_kind
                .is_some_and(|kind| K::FunctionItem.matches(kind))
        })
        .filter_map(|symbol| symbol.body_range.map(|_| symbol.item_range))
        .collect::<BTreeSet<_>>();
    let mut enclosing: Vec<Option<usize>> = Vec::with_capacity(elements.len());
    let mut opaque = BTreeSet::new();
    for (index, element) in elements.iter().enumerate() {
        let owner = if K::FunctionItem.matches(element.kind) {
            Some(index)
        } else {
            element
                .parent
                .and_then(|parent| enclosing.get(parent))
                .copied()
                .flatten()
        };
        enclosing.push(owner);
        if hazards.remove(&element.range) {
            let owner = elements.get(owner?)?.range;
            // Parameter patterns belong to the function item, before its body.
            if !callables.contains(&owner) || !owner.encloses(element.range) {
                return None;
            }
            opaque.insert(owner);
        }
    }
    hazards.is_empty().then(|| opaque.into_iter().collect())
}

fn prepare_bindings(
    source: &str,
    elements: &[SyntaxElement],
    symbols: &mut Vec<SyntaxSymbol>,
    facts: &mut StaticFacts,
    opaque_scope: bool,
    established_explicit: bool,
) {
    let opaque = if opaque_scope {
        BTreeSet::new()
    } else {
        opaque_names(source, symbols, facts)
    };
    let shorthand_sites = if symbols.iter().any(SyntaxSymbol::is_rust_shorthand_binding) {
        facts
            .bindings()
            .iter()
            .filter(|binding| binding.kind == StaticBindingKind::Shadow)
            .map(|binding| binding.name)
            .collect::<BTreeSet<_>>()
    } else {
        BTreeSet::new()
    };
    let mut same_name = BTreeMap::new();
    let mut retained = BTreeSet::new();
    let mut has_receivers = false;
    let mut conditions = facts
        .conditional_items()
        .iter()
        .map(|item| item.range)
        .collect::<Vec<_>>();
    conditions.sort_unstable();
    let mut conditions = conditions.into_iter().peekable();
    let mut conditional_end = 0;
    symbols.retain_mut(|symbol| {
        if !symbol.is_rust_local_binding() {
            return true;
        }
        while let Some(condition) =
            conditions.next_if(|condition| condition.start <= symbol.item_range.start)
        {
            conditional_end = conditional_end.max(condition.end);
        }
        let receiver = symbol.is_rust_receiver_binding();
        let generic = symbol.is_rust_generic_parameter();
        let explicit = symbol.is_rust_explicit_local_binding();
        let shorthand = symbol.is_rust_shorthand_binding();
        if shorthand
            && symbol
                .name_range
                .is_none_or(|range| !shorthand_sites.contains(&range))
        {
            return false;
        }
        if !receiver && !generic && symbol.item_range.end <= conditional_end {
            return false;
        }
        let Some(name) = source_name(source, symbol.name_range) else {
            return false;
        };
        if !receiver && !generic && !explicit && opaque.contains(name) {
            return false;
        }
        let explicit = prepare_mutable_binding(symbol, established_explicit);
        let Some(owner) = symbol.container.as_deref() else {
            return false;
        };
        let ordinal = same_name
            .entry((owner.to_owned(), name, symbol.kind))
            .or_insert(0_usize);
        // A Rust identifier cannot contain this ordinal separator.
        let category = if explicit {
            EXPLICIT
        } else if shorthand {
            "shorthand"
        } else if generic {
            "generic"
        } else if RustSymbolKind::ParameterBinding.matches(symbol.kind) {
            "parameter"
        } else {
            ""
        };
        let qualified = format!("{owner}::{name}#{category}{ordinal}");
        if !rift_core::is_portable_name(name) || !rift_core::is_portable_name(&qualified) {
            return false;
        }
        symbol.qualified_name = qualified;
        *ordinal += 1;
        if receiver {
            has_receivers = true;
        } else if !generic && !explicit {
            retained.insert(name);
        }
        true
    });
    if !retained.is_empty() {
        prepare_direct_reads(source, facts, &retained);
    }
    if has_receivers {
        let reads = elements
            .iter()
            .filter_map(|element| receiver_reference(element, elements));
        facts.add_rust_local_references(reads.collect());
    }
}

/// Written `mut` establishes a binding even when an item has the same name. Keep
/// that evidence through the ambiguity check before assigning its identity.
fn prepare_mutable_binding(symbol: &mut SyntaxSymbol, established_explicit: bool) -> bool {
    if symbol.is_rust_explicit_local_binding() && !established_explicit {
        symbol.kind = RustSymbolKind::LocalBinding.as_str();
    }
    symbol.is_rust_explicit_local_binding()
}

fn prepare_direct_reads(source: &str, facts: &mut StaticFacts, retained: &BTreeSet<&str>) {
    let reads = facts
        .rust_value_reads()
        .iter()
        .filter(|read| !read.pattern)
        .map(|read| read.range)
        .chain(facts.rust_argument_value_reads().iter().copied())
        .filter(|&range| {
            source_name(source, Some(range)).is_some_and(|name| retained.contains(name))
        })
        .map(|target| StaticReference {
            target,
            role: ReferenceRole::Read,
        })
        .collect();
    facts.add_rust_local_references(reads);
}

fn receiver_reference(
    element: &SyntaxElement,
    elements: &[SyntaxElement],
) -> Option<StaticReference> {
    if !K::SelfValue.matches(element.kind) {
        return None;
    }
    let parent = elements.get(element.parent?)?;
    // The same token is also a qualifier in paths and imports. Its immediate expression
    // parent identifies written receiver uses.
    (K::FieldExpression.matches(parent.kind)
        || K::Arguments.matches(parent.kind)
        || K::BinaryExpression.matches(parent.kind)
        || K::UnaryExpression.matches(parent.kind)
        || K::ReferenceExpression.matches(parent.kind)
        || K::ParenthesizedExpression.matches(parent.kind)
        || K::ReturnExpression.matches(parent.kind)
        || K::ExpressionStatement.matches(parent.kind)
        || K::LetDeclaration.matches(parent.kind)
        || K::Block.matches(parent.kind)
        || K::TupleExpression.matches(parent.kind)
        || K::ArrayExpression.matches(parent.kind)
        || K::IndexExpression.matches(parent.kind)
        || K::TryExpression.matches(parent.kind)
        || K::AwaitExpression.matches(parent.kind)
        || K::FieldInitializer.matches(parent.kind)
        || K::TypeCastExpression.matches(parent.kind))
    .then_some(StaticReference {
        target: element.range,
        role: ReferenceRole::Read,
    })
}

fn opaque_names<'source>(
    source: &'source str,
    symbols: &[SyntaxSymbol],
    facts: &StaticFacts,
) -> BTreeSet<&'source str> {
    let mut opaque = BTreeSet::new();
    for symbol in symbols.iter().filter(|symbol| {
        RustSymbolKind::Constant.matches(symbol.kind)
            || RustSymbolKind::Static.matches(symbol.kind)
            || (symbol.body_range.is_none()
                && (RustSymbolKind::Struct.matches(symbol.kind)
                    || RustSymbolKind::Variant.matches(symbol.kind)))
    }) {
        if let Some(name) = source_name(source, symbol.name_range) {
            opaque.insert(name.strip_prefix("r#").unwrap_or(name));
        }
    }
    for binding in facts.bindings() {
        if let Some(name) = source_name(source, Some(binding.name))
            && let Some(raw) = name.strip_prefix("r#")
        {
            opaque.insert(raw);
        }
    }
    opaque
}

fn source_name(source: &str, range: Option<ByteRange>) -> Option<&str> {
    let range = range?;
    source.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
}
