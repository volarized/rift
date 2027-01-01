//! Indexes ECMAScript function values from captured syntax ranges.

use rift_syntax::{EcmaScriptNodeKind, EcmaScriptSymbolKind};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use rift_protocol::read::SymbolKind;
use rift_syntax::{ByteRange, StaticFacts, SyntaxSymbol};

use super::{File, Work};
use crate::EnclosingDefinitions;

/// ECMAScript scope tables refer to the file's syntax by declaration ordinal.
#[derive(Debug)]
pub(super) struct Scopes {
    values: BTreeMap<ByteRange, Option<usize>>,
    classes: EnclosingDefinitions<usize>,
    definitions: EnclosingDefinitions<usize>,
    expression_types: EnclosingDefinitions<ByteRange>,
    callables: EnclosingDefinitions<usize>,
    /// Every arrow function and function expression, named or not.
    pub(super) function_values: EnclosingDefinitions<ByteRange>,
    pub(super) functions: EnclosingDefinitions<ByteRange>,
    pub(super) blocks: EnclosingDefinitions<ByteRange>,
    pub(super) deferred: EnclosingDefinitions<ByteRange>,
    pub(super) used: usize,
    bytes: OnceLock<usize>,
}

impl Scopes {
    pub(super) fn new(file: &File<'_>, work: &mut Work) -> Self {
        let before = work.used;
        let captured = FunctionScopes::capture(file.facts, work);
        let value_ranges = crate::EnclosingDefinitions::new(
            captured
                .values
                .iter()
                .filter(|(value, range)| value == range)
                .map(|(_, range)| (range.start, range.end, *range))
                .collect::<Vec<_>>(),
        );
        let function_values = crate::EnclosingDefinitions::new(
            captured
                .values
                .values()
                .map(|range| (range.start, range.end, *range))
                .collect::<BTreeSet<_>>(),
        );
        let deferred = deferred_scopes(file, work);
        let mut classes = Vec::new();
        let mut definitions = Vec::new();
        let mut callables = Vec::new();
        let mut fields = BTreeSet::new();
        let mut values: BTreeMap<ByteRange, Option<usize>> = BTreeMap::new();
        for (ordinal, symbol) in file.document.facts.symbols().iter().enumerate() {
            if symbol.is_ecmascript_package_binding() {
                continue;
            }
            work.charge();
            let entry = (symbol.range.start, symbol.range.end, ordinal);
            let class_body = if symbol.kind == EcmaScriptSymbolKind::Class.as_str() {
                symbol.body_range
            } else {
                file.javascript_class_value_body(symbol)
            };
            if let Some(body) = class_body {
                classes.push((body.start, body.end, ordinal));
            }
            if let Some(range) = captured.callable(symbol, &value_ranges) {
                callables.push((range.start, range.end, ordinal));
                if captured.values.contains_key(&range) {
                    values
                        .entry(range)
                        .and_modify(|owner| *owner = None)
                        .or_insert(Some(ordinal));
                }
                if EcmaScriptSymbolKind::Field.matches(symbol.kind) {
                    fields.insert(range);
                }
            }
            definitions.push(entry);
        }
        let functions = captured
            .functions
            .into_iter()
            .filter(|range| !fields.contains(range))
            .map(|range| (range.start, range.end, range))
            .collect::<Vec<_>>();
        Self {
            values,
            classes: crate::EnclosingDefinitions::new(classes),
            deferred,
            definitions: crate::EnclosingDefinitions::new(definitions),
            expression_types: expression_types(file, work),
            function_values,
            callables: crate::EnclosingDefinitions::new(callables),
            functions: crate::EnclosingDefinitions::new(functions),
            blocks: crate::EnclosingDefinitions::new(
                captured
                    .blocks
                    .into_iter()
                    .map(|range| (range.start, range.end, range))
                    .collect::<Vec<_>>(),
            ),
            used: work.used.saturating_sub(before),
            bytes: OnceLock::new(),
        }
    }

    pub(super) fn reusable(file: &File<'_>) -> bool {
        // Scope construction reads class-value assignments selected by conditional admission.
        // ECMAScript normally has no such conditions, but require that proof before reuse.
        file.facts.conditional_items().is_empty()
            && (file.document.facts.symbols().len() >= 16 || file.facts.calls().len() >= 16)
    }

    pub(super) fn value_owner<'source>(
        &self,
        file: &File<'source>,
        scope: ByteRange,
    ) -> Option<&'source SyntaxSymbol> {
        let ordinal = self.values.get(&scope).copied().flatten()?;
        file.document.facts.symbols().get(ordinal)
    }

    /// The written type belongs to an expression inside the declaration.
    /// A property declared inside a type literal keeps its own signature.
    pub(super) fn expression_type(&self, file: &File<'_>, range: ByteRange) -> bool {
        let Some(written) = self.expression_types.resolve(range.start, range.end) else {
            return false;
        };
        self.definition(file, range.start, range.end)
            .is_none_or(|owner| !written.encloses(owner.range))
    }

    pub(super) fn class<'source>(
        &self,
        file: &File<'source>,
        start: u64,
        end: u64,
    ) -> Option<&'source SyntaxSymbol> {
        Self::symbol_at(&self.classes, file, start, end)
    }

    pub(super) fn definition<'source>(
        &self,
        file: &File<'source>,
        start: u64,
        end: u64,
    ) -> Option<&'source SyntaxSymbol> {
        Self::symbol_at(&self.definitions, file, start, end)
    }

    pub(super) fn callable<'source>(
        &self,
        file: &File<'source>,
        start: u64,
        end: u64,
    ) -> Option<&'source SyntaxSymbol> {
        Self::symbol_at(&self.callables, file, start, end)
    }

    fn symbol_at<'source>(
        definitions: &EnclosingDefinitions<usize>,
        file: &File<'source>,
        start: u64,
        end: u64,
    ) -> Option<&'source SyntaxSymbol> {
        let ordinal = *definitions.resolve(start, end)?;
        file.document.facts.symbols().get(ordinal)
    }

    pub(super) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (classes, tracker) = self.classes.get_heap_size_with_tracker(tracker);
        let (definitions, tracker) = self.definitions.get_heap_size_with_tracker(tracker);
        let (expression_types, tracker) = self.expression_types.get_heap_size_with_tracker(tracker);
        let (callables, tracker) = self.callables.get_heap_size_with_tracker(tracker);
        let (function_values, tracker) = self.function_values.get_heap_size_with_tracker(tracker);
        let (functions, tracker) = self.functions.get_heap_size_with_tracker(tracker);
        let (blocks, tracker) = self.blocks.get_heap_size_with_tracker(tracker);
        let (deferred, tracker) = self.deferred.get_heap_size_with_tracker(tracker);
        let bytes = classes
            .saturating_add(definitions)
            .saturating_add(expression_types)
            .saturating_add(callables)
            .saturating_add(function_values)
            .saturating_add(functions)
            .saturating_add(blocks)
            .saturating_add(deferred)
            .saturating_add(rift_protocol::btree_material_bytes::<
                ByteRange,
                Option<usize>,
            >(self.values.len()));
        (bytes, tracker)
    }

    pub(super) fn bytes(&self) -> usize {
        *self.bytes.get_or_init(|| {
            let (bytes, _) = self.retained_size(get_size2::StandardTracker::new());
            bytes
                .saturating_add(std::mem::size_of::<Self>())
                .saturating_add(2 * std::mem::size_of::<usize>())
                .saturating_add(128)
        })
    }
}

impl File<'_> {
    /// A held class body belongs to the exact physical variable that initializes it.
    pub(super) fn javascript_class_value_body(&self, symbol: &SyntaxSymbol) -> Option<ByteRange> {
        if symbol.syntax_element_kind != Some(EcmaScriptNodeKind::VariableDeclarator.as_str()) {
            return None;
        }
        let body = *self.javascript_class_bodies.get(&symbol.name_range?)?;
        symbol.body_range?.encloses(body).then_some(body)
    }
}

fn expression_types(file: &File<'_>, work: &mut Work) -> EnclosingDefinitions<ByteRange> {
    use rift_syntax::StaticValueKind;
    EnclosingDefinitions::new(file.facts.values().iter().filter_map(|value| {
        if !matches!(
            value.kind,
            StaticValueKind::Assertion | StaticValueKind::Satisfies
        ) {
            return None;
        }
        work.charge();
        let written = value.alternative?;
        Some((written.start, written.end, written))
    }))
}

fn deferred_scopes(file: &File<'_>, work: &mut Work) -> crate::EnclosingDefinitions<ByteRange> {
    let mut callees = Vec::new();
    for call in file.facts.calls() {
        work.charge();
        let range = call.callee_range;
        callees.push((range.start, range.end, range));
    }
    let immediate = crate::EnclosingDefinitions::new(callees);
    let mut functions = BTreeSet::new();
    for &(range, _) in file.facts.function_values() {
        work.charge();
        functions.insert(range);
    }
    for symbol in file.document.facts.symbols() {
        if symbol.is_ecmascript_package_binding() {
            continue;
        }
        work.charge();
        if matches!(
            EcmaScriptSymbolKind::parse(symbol.kind),
            Some(EcmaScriptSymbolKind::Function | EcmaScriptSymbolKind::Method)
        ) && let Some(body) = symbol.body_range
        {
            // Decorators and computed names execute before the function's parameters and body.
            let start = symbol
                .name_range
                .filter(|name| name.end <= body.start)
                .map_or(body.start, |name| name.end);
            functions.insert(ByteRange {
                start,
                end: body.end,
            });
        }
    }
    let spans = functions
        .into_iter()
        .filter(|range| immediate.resolve(range.start, range.end).is_none())
        .map(|range| (range.start, range.end, range))
        .collect::<Vec<_>>();
    crate::EnclosingDefinitions::new(spans)
}

#[derive(Default)]
struct FunctionScopes {
    values: BTreeMap<ByteRange, ByteRange>,
    functions: Vec<ByteRange>,
    blocks: Vec<ByteRange>,
}

impl FunctionScopes {
    fn capture(facts: &StaticFacts, work: &mut Work) -> Self {
        let mut captured = Self::default();
        for &(range, value) in facts.function_values() {
            work.charge();
            captured.values.insert(value, range);
        }
        for &range in facts.function_scopes() {
            work.charge();
            captured.functions.push(range);
        }
        for &range in facts.static_blocks() {
            work.charge();
            captured.blocks.push(range);
        }
        captured
    }

    fn callable(
        &self,
        symbol: &SyntaxSymbol,
        values: &crate::EnclosingDefinitions<ByteRange>,
    ) -> Option<ByteRange> {
        if matches!(
            EcmaScriptSymbolKind::parse(symbol.kind),
            Some(EcmaScriptSymbolKind::Function | EcmaScriptSymbolKind::Method)
        ) {
            if symbol.syntax_element_kind == Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
            {
                let body = symbol.body_range?;
                return values
                    .resolve(body.start, body.end)
                    .copied()
                    .filter(|range| symbol.item_range.encloses(*range));
            }
            return Some(symbol.range);
        }
        if !symbol.kinds.contains(&SymbolKind::Callable) {
            return None;
        }
        self.values.get(&symbol.body_range?).copied()
    }
}
