//! Checks effects in complete original Rust scope ranges.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use rift_syntax::{
    ByteRange, RustAttribute, RustGrammarSyntaxKind as K, RustKeyword, RustMacroName, RustStdName,
    RustSymbolKind, ScopeRange, StaticRustMacroBarrier,
};

use super::{Scope, SelectedFile, consume, group};
use crate::analyzer::module::rust::configuration::{Configuration, split};

type Modules<'callback> = Option<&'callback mut dyn FnMut(ByteRange, &Scope) -> Option<()>>;

pub(super) struct Tokens<'a> {
    rows: Vec<(ByteRange, &'a str)>,
    /// The function bodies outside the crate-level macro calls, sorted and disjoint. No
    /// macro that a body defines or imports by name is in textual scope after it.
    bodies: Vec<ByteRange>,
    facts: Option<&'a rift_syntax::StaticFacts>,
    inert_items: BTreeSet<ByteRange>,
    bindings: BTreeSet<String>,
    pub(super) complete: bool,
    /// Thread-local invocations that left `complete` false until the outward pass checks
    /// them, and the value `complete` takes once it has.
    pending: (Vec<ByteRange>, bool),
    depth: usize,
    work: Cell<usize>,
}

impl<'a> Tokens<'a> {
    pub(super) fn new(
        file: &'a SelectedFile<'a>,
        configuration: Option<&Configuration<'_>>,
    ) -> Option<Self> {
        Self::with_capture(file, None, configuration)
    }

    pub(super) fn with_capture(
        file: &'a SelectedFile<'a>,
        selected: Option<&str>,
        configuration: Option<&Configuration<'_>>,
    ) -> Option<Self> {
        let limits = file.syntax.syntax_limits()?;
        let mut broken = BTreeSet::new();
        let range = ByteRange {
            start: 0,
            end: u64::try_from(file.source.len()).ok()?,
        };
        let rows = Self::scan_rows(file, range, limits, &mut broken)?;
        let bodies = written_bodies(file);
        let mut result = Self {
            rows,
            facts: file.syntax.static_facts(),
            inert_items: BTreeSet::new(),
            bindings: exported_macros(file, &bodies),
            bodies,
            complete: true,
            pending: (Vec::new(), false),
            depth: limits.syntax_depth_max(),
            work: Cell::new(0),
        };
        let scopes = file.syntax.scope()?;
        if !matches!(scopes.first(), Some((ScopeRange::File, _))) {
            return None;
        }
        let isolated = match (selected, configuration) {
            (Some(_), Some(configuration)) => {
                let mut isolated = result.inactive_modules(file, configuration)?;
                isolated.extend(result.local_inline_modules(file, configuration)?);
                isolated.sort_unstable();
                isolated.dedup();
                isolated
            }
            _ => Vec::new(),
        };
        for (place, children) in scopes {
            let scope_range = match place {
                ScopeRange::File => range,
                ScopeRange::Inner(inner) => *inner,
            };
            if within(&isolated, scope_range) {
                continue;
            }
            let Some(children) = children else {
                result.complete = false;
                continue;
            };
            let top_level =
                *place == ScopeRange::File && file.syntax.left_out_declaration_count() == 0;
            for child in children {
                if broken.contains(child) {
                    result.complete = false;
                    continue;
                }
                if super::macro_export_attribute(file, *child) {
                    result.charge(file.syntax.symbols().len())?;
                    continue;
                }
                result.names(*child, configuration, top_level)?;
            }
        }
        for (range, _, children) in file.syntax.macro_invocations()? {
            if broken.contains(range) || within(&isolated, *range) {
                continue;
            }
            if let Some(bare) = thread_local_statics(&result.range(*range)?, result.depth)
                && (children.is_none() || !bare)
            {
                result.pending.0.push(*range);
                continue;
            }
            if children.is_none() {
                result.complete = false;
                continue;
            }
            result.invocation_names(*range, selected)?;
        }
        if !result.pending.0.is_empty() {
            result.pending.1 = result.complete;
            result.complete = false;
        }
        Some(result)
    }

    fn scan_rows(
        file: &'a SelectedFile<'a>,
        range: ByteRange,
        limits: rift_syntax::SyntaxLimits,
        broken: &mut BTreeSet<ByteRange>,
    ) -> Option<Vec<(ByteRange, &'a str)>> {
        let mut rows = Vec::new();
        let scan = |range, rows: &mut Vec<(ByteRange, &'a str)>| {
            rift_syntax::tokens(file.source, range, limits, |range| {
                let Some(text) = super::text_range(file.source, range) else {
                    return false;
                };
                if rows.len() >= limits.syntax_elements_max() {
                    return false;
                }
                rows.push((range, text));
                true
            })
        };

        if !scan(range, &mut rows) {
            if !file.syntax.has_errors() {
                return None;
            }
            rows.clear();
            let children = file.syntax.scope()?.first()?.1.as_ref();
            let ranges = children.cloned().unwrap_or_else(|| {
                super::events(file)
                    .into_iter()
                    .map(|event| match event {
                        super::Event::Symbol(symbol) => symbol.item_range,
                        super::Event::Invocation((range, _, _)) => *range,
                        super::Event::Item(range) => range,
                    })
                    .collect()
            });
            for child in ranges {
                let start = rows.len();
                if !scan(child, &mut rows) {
                    rows.truncate(start);
                    broken.insert(child);
                }
            }
        }
        Some(rows)
    }

    fn inactive_modules(
        &self,
        file: &SelectedFile<'_>,
        configuration: &Configuration<'_>,
    ) -> Option<Vec<ByteRange>> {
        let Some(facts) = self.facts else {
            return Some(Vec::new());
        };
        let conditions = facts.conditional_items();
        if conditions.is_empty() {
            return Some(Vec::new());
        }
        let barriers = facts.rust_macro_barriers();
        let symbols = file.syntax.symbols();
        self.charge(
            barriers
                .len()
                .checked_add(symbols.len())?
                .checked_add(conditions.len())?,
        )?;
        let blocked = barriers
            .iter()
            .map(|barrier| barrier.item)
            .collect::<BTreeSet<_>>();
        let candidates = symbols
            .iter()
            .filter(|symbol| {
                symbol.container.is_none()
                    && symbol.syntax_element_kind == Some(K::MOD_ITEM)
                    && symbol.body_range.is_some()
                    && !blocked.contains(&symbol.item_range)
            })
            .map(|symbol| symbol.item_range)
            .collect::<BTreeSet<_>>();
        let mut inactive = BTreeSet::new();
        for item in conditions {
            if !candidates.contains(&item.range) {
                continue;
            }
            let attribute = self.range(item.attribute)?;
            if let ["#", "[", RustAttribute::CFG, "(", predicate @ .., ")", "]"] =
                attribute.as_slice()
            {
                self.charge(predicate.len().checked_mul(self.depth)?)?;
                if configuration.condition(predicate) == Some(false) {
                    inactive.insert(item.range);
                }
            }
        }
        Some(inactive.into_iter().collect())
    }

    fn local_inline_modules(
        &self,
        file: &SelectedFile<'_>,
        configuration: &Configuration<'_>,
    ) -> Option<Vec<ByteRange>> {
        let Some(facts) = self.facts else {
            return Some(Vec::new());
        };
        let symbols = file.syntax.symbols();
        let scopes = file.syntax.scope()?;
        let barriers = facts.rust_macro_barriers();
        let definitions = facts.rust_macro_definitions();
        self.charge(
            symbols
                .len()
                .checked_add(scopes.len())?
                .checked_add(barriers.len())?
                .checked_add(definitions.len())?,
        )?;
        let complete_scopes = scopes
            .iter()
            .filter(|(_, children)| children.is_some())
            .map(|(place, _)| *place)
            .collect::<BTreeSet<ScopeRange>>();
        let incomplete_scopes = scopes
            .iter()
            .filter(|(_, children)| children.is_none())
            .filter_map(|(place, _)| place.resolve(file.source))
            .collect::<Vec<_>>();
        let function_prefixes = symbols
            .iter()
            .filter(|symbol| symbol.syntax_element_kind == Some(K::FUNCTION_ITEM))
            .map(|symbol| (symbol.item_range, symbol.range.start))
            .collect::<BTreeMap<_, _>>();
        let mut effects = definitions
            .iter()
            .map(|definition| definition.item)
            .collect::<BTreeSet<_>>();
        for StaticRustMacroBarrier { item, scope, .. } in barriers {
            if !complete_scopes.contains(scope) {
                continue;
            }
            let test_function = function_prefixes.get(item).is_some_and(|start| {
                self.range(ByteRange {
                    start: *start,
                    end: item.start,
                })
                .is_some_and(|attributes| attributes == ["#", "[", RustAttribute::TEST, "]"])
            });
            if !test_function {
                effects.insert(*item);
            }
        }
        let mut modules = Vec::new();
        for symbol in symbols.iter().filter(|symbol| {
            symbol.container.is_none() && symbol.syntax_element_kind == Some(K::MOD_ITEM)
        }) {
            let Some(body) = symbol.body_range else {
                continue;
            };
            // A nested inline module has its own import namespace. Only omit
            // its checked scope from the enclosing derive proof, and keep any
            // explicit macro declarations or possible module-level effects.
            if complete_scopes.contains(&ScopeRange::Inner(body))
                && self.configured_item(symbol.item_range, Some(configuration)) == Some(true)
                && self
                    .charge(effects.len().checked_add(incomplete_scopes.len())?)
                    .is_some()
                && !incomplete_scopes.iter().any(|scope| body.encloses(*scope))
                && !effects.iter().any(|effect| body.encloses(*effect))
            {
                modules.push(symbol.item_range);
            }
        }
        Some(modules)
    }

    pub(super) fn range(&self, range: ByteRange) -> Option<Vec<&'a str>> {
        let rows = self.rows_in(range)?;
        Some(rows.iter().map(|(_, token)| *token).collect())
    }

    /// The tokens of `range` outside the function bodies in it.
    fn outside_bodies(&self, range: ByteRange) -> Option<Vec<&'a str>> {
        let rows = self.rows_in(range)?.iter();
        let outside = rows.filter(|(row, _)| !within(&self.bodies, *row));
        Some(outside.map(|(_, token)| *token).collect())
    }

    fn rows_in(&self, range: ByteRange) -> Option<&[(ByteRange, &'a str)]> {
        let start = self
            .rows
            .partition_point(|(row, _)| row.start < range.start);
        let end = self.rows.partition_point(|(row, _)| row.end <= range.end);
        let rows = self.rows.get(start..end)?;
        if rows
            .iter()
            .any(|(row, _)| row.start < range.start || row.end > range.end)
        {
            return None;
        }
        self.charge(rows.len())?;
        Some(rows)
    }

    pub(super) fn outward_bindings(
        &mut self,
        child: &SelectedFile<'_>,
        name: Option<&str>,
        scope: &Scope,
        library: bool,
    ) -> Option<BTreeSet<String>> {
        let (_, children) = child.syntax.scope()?.first()?;
        let children = children.as_ref()?;
        let (imported, invoked) = self.standard_thread_locals(child, children, scope)?;
        let mut bindings = BTreeSet::new();
        for &range in children {
            if super::macro_export_attribute(child, range) {
                self.charge(child.syntax.symbols().len())?;
                continue;
            }
            let input = self.range(range)?;
            if self.inert_item(range) || invoked.contains(&range) {
                continue;
            }
            if imported.contains(&range) {
                continue;
            }
            if name.is_some() && super::invocation_name(child.source, range) == name {
                let body = super::chain::invocation_body(&input)?;
                let (predicate, body) = super::chain::captured_predicate_body(body)?;
                self.charge(predicate.len().checked_mul(self.depth)?)?;
                super::cfg(predicate, library, self.depth)?;
                items(body, self.depth, |item| {
                    self.outward_item(item, scope, library, &mut bindings)
                })?;
            } else {
                self.outward_item(&input, scope, library, &mut bindings)?;
            }
        }
        if !imported.is_empty() {
            // The checked import must be the only `thread_local` binding of the module.
            if !invoked.is_empty() && bindings.contains(RustMacroName::THREAD_LOCAL) {
                return None;
            }
            bindings.insert(RustMacroName::THREAD_LOCAL.to_owned());
        }
        (!name.is_some_and(|name| bindings.contains(name))).then_some(bindings)
    }

    pub(super) fn verified_thread_locals(
        &mut self,
        child: &SelectedFile<'_>,
        scope: &Scope,
        library: bool,
    ) -> Option<BTreeSet<ByteRange>> {
        self.outward_bindings(child, None, scope, library)?;
        let (_, children) = child.syntax.scope()?.first()?;
        Some(
            self.standard_thread_locals(child, children.as_ref()?, scope)?
                .1,
        )
    }

    /// Whether the top-level items of `child` import the standard `thread_local` macro,
    /// and the `thread_local` invocations it checked. Each invocation must resolve to the
    /// standard library macro and declare only statics, which bind no macro name.
    fn standard_thread_locals(
        &mut self,
        child: &SelectedFile<'_>,
        children: &[ByteRange],
        scope: &Scope,
    ) -> Option<(BTreeSet<ByteRange>, BTreeSet<ByteRange>)> {
        let mut imported = BTreeSet::new();
        for pair in children.windows(2) {
            // Only an outer attribute can start a two-item import.
            if super::text_range(child.source, pair[0]).is_none_or(|text| !text.starts_with('#')) {
                continue;
            }
            let range = ByteRange {
                start: pair[0].start,
                end: pair[1].end,
            };
            if standard_thread_local_import(&self.range(range)?) {
                imported.extend(pair);
            }
        }
        let mut bare = false;
        let mut invoked = BTreeSet::new();
        for &range in children {
            if self.inert_item(range) {
                continue;
            }
            let input = self.range(range)?;
            if standard_thread_local_import(&input) {
                imported.insert(range);
            } else if let Some(name) = thread_local_statics(&input, self.depth) {
                bare |= name;
                invoked.insert(range);
            }
        }
        if invoked.is_empty() {
            return Some((imported, invoked));
        }
        if !scope.complete
            || scope.standard < super::Standard::Crate
            || self.bindings.contains(RustStdName::STD)
            || child
                .syntax
                .symbols()
                .iter()
                .any(|symbol| symbol.container.is_none() && symbol.name == RustStdName::STD)
        {
            return None;
        }
        // The checked invocations were the only unknown names of the module.
        if self
            .pending
            .0
            .iter()
            .all(|range| invoked.iter().any(|item| item.encloses(*range)))
        {
            self.complete |= self.pending.1;
        }
        if bare
            && imported.is_empty()
            && !(scope.standard == super::Standard::Prelude
                && self.standard_prelude(RustMacroName::THREAD_LOCAL, scope))
        {
            return None;
        }
        (!bare || !scope.contains_key(RustMacroName::THREAD_LOCAL)).then_some((imported, invoked))
    }

    fn outward_item(
        &self,
        mut input: &[&str],
        scope: &Scope,
        library: bool,
        bindings: &mut BTreeSet<String>,
    ) -> Option<()> {
        while consume(&mut input, &["#"]) {
            let _ = consume(&mut input, &["!"]);
            let attribute = group(&mut input, "[", "]")?;
            let complete = match attribute {
                [RustAttribute::DERIVE, "(", names @ .., ")"] => self.derives(names, scope, true),
                _ => self.attribute(attribute, scope, library, self.depth, true),
            };
            if attribute.contains(&RustAttribute::MACRO_USE) || !complete {
                return None;
            }
        }
        visibility(&mut input)?;
        match input {
            [RustKeyword::USE, ..] => {
                bindings.extend(named_imports(input, self.depth)?);
                Some(())
            }
            [RustKeyword::MACRO_RULES, "!", rest @ ..] => {
                let mut rest = rest;
                bindings.insert(identifier(&mut rest)?);
                Some(())
            }
            [RustKeyword::EXTERN, RustKeyword::CRATE, ..] => None,
            []
            | [
                RustKeyword::MOD
                | RustKeyword::FN
                | RustKeyword::IMPL
                | RustKeyword::STRUCT
                | RustKeyword::ENUM
                | RustKeyword::UNION
                | RustKeyword::TRAIT
                | RustKeyword::TYPE
                | RustKeyword::CONST
                | RustKeyword::STATIC
                | RustKeyword::UNSAFE
                | RustKeyword::ASYNC
                | RustKeyword::EXTERN,
                ..,
            ] => Some(()),
            _ => None,
        }
    }

    pub(super) fn charge(&self, count: usize) -> Option<()> {
        crate::ResolutionBudget::current().ready()?;
        let work = self
            .work
            .get()
            .checked_add(count)
            .or_else(|| crate::ResolutionBudget::current().overrun())?;
        self.work.set(work);
        Some(())
    }

    /// The original tokens this value scanned. Comments are not tokens, so a comment
    /// changes neither this count nor a budget charged with it.
    pub(super) fn visited(&self) -> usize {
        self.rows.len()
    }

    fn names(
        &mut self,
        range: ByteRange,
        configuration: Option<&Configuration<'_>>,
        top_level: bool,
    ) -> Option<()> {
        let tokens = self.range(range)?;
        if self.ordinary_extern_crate(range, &tokens, configuration)
            || (top_level && self.inactive_glob(range, &tokens, configuration))
        {
            self.inert_items.insert(range);
            return Some(());
        }
        self.names_tokens(&tokens)
    }

    pub(super) fn inert_item(&self, range: ByteRange) -> bool {
        self.inert_items.contains(&range)
    }

    fn inactive_glob(
        &self,
        range: ByteRange,
        mut input: &[&str],
        configuration: Option<&Configuration<'_>>,
    ) -> bool {
        visibility(&mut input).is_some()
            && input.first() == Some(&RustKeyword::USE)
            && input.last() == Some(&";")
            && input.contains(&"*")
            && self.configured_item(range, configuration) == Some(false)
    }

    fn ordinary_extern_crate(
        &self,
        range: ByteRange,
        mut input: &[&str],
        configuration: Option<&Configuration<'_>>,
    ) -> bool {
        if visibility(&mut input).is_none()
            || !consume(&mut input, &[RustKeyword::EXTERN, RustKeyword::CRATE])
            || identifier(&mut input).is_none()
            || input != [";"]
        {
            return false;
        }
        self.configured_item(range, configuration).is_some()
    }

    pub(super) fn configured_item(
        &self,
        range: ByteRange,
        configuration: Option<&Configuration<'_>>,
    ) -> Option<bool> {
        let facts = self.facts?;
        let barriers = facts.rust_macro_barriers();
        let conditions = facts.conditional_items();
        // Outer attributes occupy separate syntax ranges. Check the bound
        // item ranges before treating the declaration as macro-inert.
        self.charge(barriers.len().checked_add(conditions.len())?)?;
        if barriers.iter().any(|barrier| barrier.item == range) {
            return None;
        }
        let mut admitted = true;
        for item in conditions.iter().filter(|item| item.range == range) {
            let attribute = self.range(item.attribute)?;
            let ["#", "[", RustAttribute::CFG, "(", predicate @ .., ")", "]"] =
                attribute.as_slice()
            else {
                return None;
            };
            self.charge(predicate.len().checked_mul(self.depth)?)?;
            admitted &= configuration?.condition(predicate)?;
        }
        Some(admitted)
    }

    fn invocation_names(&mut self, range: ByteRange, captured: Option<&str>) -> Option<()> {
        let tokens = self.range(range)?;
        if compile_error_tokens(&tokens) {
            return Some(());
        }
        let mut input = tokens.as_slice();
        let name = identifier(&mut input)?;
        if !consume(&mut input, &["!"]) {
            return None;
        }
        let close = match *input.first()? {
            "(" => ")",
            "[" => "]",
            "{" => "}",
            _ => return None,
        };
        let open = *input.first()?;
        let body = group(&mut input, open, close)?;
        if !input.is_empty() {
            return None;
        }
        self.charge(body.len().checked_mul(2)?)?;
        let body = if captured == Some(name.as_str()) {
            super::chain::captured_predicate_body(body)?.1
        } else {
            body
        };
        items(body, self.depth, |item| self.names_tokens(item))
    }

    fn names_tokens(&mut self, tokens: &[&str]) -> Option<()> {
        let mut input = tokens;
        let mut exported = false;
        while consume(&mut input, &["#"]) {
            let _ = consume(&mut input, &["!"]);
            let value = group(&mut input, "[", "]")?;
            if matches!(
                value,
                [RustAttribute::MACRO_EXPORT]
                    | [
                        RustAttribute::MACRO_EXPORT,
                        "(",
                        RustAttribute::LOCAL_INNER_MACROS,
                        ")"
                    ]
            ) && !exported
            {
                exported = true;
            } else if !self.attribute(value, &Scope::default(), true, self.depth, false) {
                self.complete = false;
            }
            if value.iter().any(|token| {
                [
                    RustAttribute::NO_IMPLICIT_PRELUDE,
                    RustAttribute::PROC_MACRO,
                    RustAttribute::PROC_MACRO_DERIVE,
                    RustAttribute::PROC_MACRO_ATTRIBUTE,
                ]
                .contains(token)
            }) {
                self.complete = false;
            }
        }
        visibility(&mut input)?;
        if exported && !input.starts_with(&[RustKeyword::MACRO_RULES, "!"]) {
            self.complete = false;
        }
        if consume(&mut input, &[RustKeyword::USE]) {
            if imports(&mut input, None, &mut self.bindings, self.depth).is_none()
                || !consume(&mut input, &[";"])
                || !input.is_empty()
            {
                self.complete = false;
            }
        } else if input.starts_with(&[RustKeyword::EXTERN, RustKeyword::CRATE]) {
            self.complete = false;
        } else if consume(&mut input, &[RustKeyword::MACRO_RULES, "!"]) {
            self.bindings.insert(identifier(&mut input)?);
        }
        Some(())
    }

    fn attribute(
        &self,
        input: &[&str],
        scope: &Scope,
        library: bool,
        depth: usize,
        validate: bool,
    ) -> bool {
        if depth == 0 {
            return false;
        }
        match input {
            [RustAttribute::CFG, "(", predicate @ .., ")"] => {
                super::cfg(predicate, library, depth).is_some()
            }
            [RustAttribute::CFG_ATTR, "(", body @ .., ")"] => {
                if body
                    .len()
                    .checked_mul(depth)
                    .and_then(|work| self.charge(work))
                    .is_none()
                {
                    return false;
                }
                let Some(parts) = split(body) else {
                    return false;
                };
                let [predicate, attributes @ ..] = parts.as_slice() else {
                    return false;
                };
                !attributes.is_empty()
                    && super::cfg(predicate, library, depth).is_some()
                    && attributes.iter().all(|attribute| {
                        (attributes.len() == 1
                            || matches!(
                                attribute.first(),
                                Some(
                                    &(RustAttribute::ALLOW
                                        | RustAttribute::WARN
                                        | RustAttribute::DENY
                                        | RustAttribute::FORBID
                                        | RustAttribute::EXPECT
                                        | RustAttribute::DOC
                                        | RustAttribute::FEATURE)
                                )
                            ))
                            && self.attribute(attribute, scope, library, depth - 1, validate)
                    })
            }
            [RustAttribute::DERIVE, "(", names @ .., ")"] => {
                (!validate || library) && self.derives(names, scope, validate)
            }
            // The built-in doc attribute only takes the included text as its value.
            [
                RustAttribute::DOC,
                "=",
                RustMacroName::INCLUDE_STR,
                "!",
                "(",
                path,
                ")",
            ] => path.starts_with('"') && path.ends_with('"'),
            [RustAttribute::DOC, rest @ ..] => !rest.contains(&"!"),
            [
                RustAttribute::ALLOW
                | RustAttribute::WARN
                | RustAttribute::DENY
                | RustAttribute::FORBID
                | RustAttribute::EXPECT
                | RustAttribute::INLINE
                | RustAttribute::DEPRECATED
                | RustAttribute::MUST_USE
                | RustAttribute::REPR,
                "(",
                rest @ ..,
                ")",
            ] => !rest
                .iter()
                .any(|token| ["!", "$", "{", "}"].contains(token)),
            [
                RustAttribute::INLINE
                | RustAttribute::COLD
                | RustAttribute::TRACK_CALLER
                | RustAttribute::MUST_USE
                | RustAttribute::NON_EXHAUSTIVE
                | RustAttribute::MACRO_USE
                | RustAttribute::NO_STD,
            ] => true,
            [RustAttribute::FEATURE, "(", rest @ .., ")"] => !rest
                .iter()
                .any(|token| ["!", "$", "{", "}"].contains(token)),
            _ => false,
        }
    }

    fn derives(&self, names: &[&str], scope: &Scope, validate: bool) -> bool {
        if validate && !self.complete {
            return false;
        }
        let mut input = names;
        while !input.is_empty() {
            let Some(name) = identifier(&mut input) else {
                return false;
            };
            if ![
                "Clone",
                "Copy",
                "Debug",
                "Default",
                "Eq",
                "Hash",
                "Ord",
                "PartialEq",
                "PartialOrd",
            ]
            .contains(&name.as_str())
                || (validate
                    && (self.bindings.contains(&name)
                        || !scope.complete
                        || scope.contains_key(&name)))
            {
                return false;
            }
            if !input.is_empty() && !consume(&mut input, &[","]) {
                return false;
            }
        }
        true
    }

    pub(super) fn item(&self, range: ByteRange, scope: &mut Scope, library: bool) -> Option<()> {
        let tokens = self.range(range)?;
        if self.inert_item(range) {
            return Some(());
        }
        self.item_tokens(&tokens, scope, library, self.depth, true, &mut None)
    }

    /// The effects of an item that the file itself writes, not one inside a macro call. A
    /// function or method changes the textual scope of macros by its attributes and its
    /// header at most, so its body is not read.
    pub(super) fn written_item(
        &self,
        range: ByteRange,
        scope: &mut Scope,
        library: bool,
        validate: bool,
    ) -> Option<()> {
        let tokens = self.outside_bodies(range)?;
        if self.inert_item(range) {
            return Some(());
        }
        self.item_tokens(&tokens, scope, library, self.depth, validate, &mut None)
    }

    pub(super) fn empty_invocation(&self, range: ByteRange, name: &str) -> bool {
        let Some(tokens) = self.range(range) else {
            return false;
        };
        let mut input = tokens.as_slice();
        if !consume(&mut input, &[name, "!"]) {
            return false;
        }
        let Some(close) = input.first().and_then(|open| match *open {
            "(" => Some(")"),
            "[" => Some("]"),
            "{" => Some("}"),
            _ => None,
        }) else {
            return false;
        };
        let open = input[0];
        let Some(body) = group(&mut input, open, close) else {
            return false;
        };
        let _ = consume(&mut input, &[";"]);
        body.is_empty() && input.is_empty()
    }

    #[cfg(test)]
    pub(super) fn definition_modules(
        &self,
        range: ByteRange,
        name: &str,
        mut callback: impl FnMut(ByteRange, &str, bool, &[rift_core::ProjectPath]) -> Option<()>,
    ) -> Option<()> {
        self.definition_items(range, name, &mut callback, &mut |_, _, _| Some(()))
    }

    pub(super) fn definition_items(
        &self,
        range: ByteRange,
        name: &str,
        callback: &mut impl FnMut(ByteRange, &str, bool, &[rift_core::ProjectPath]) -> Option<()>,
        export: &mut dyn FnMut(ByteRange, String, Vec<String>) -> Option<()>,
    ) -> Option<()> {
        let tokens = self.range(range)?;
        let mut input = tokens.as_slice();
        while consume(&mut input, &["#"]) {
            if consume(&mut input, &["!"]) {
                return None;
            }
            let value = group(&mut input, "[", "]")?;
            if !matches!(
                value.first(),
                Some(&RustAttribute::CFG | &RustAttribute::DOC)
            ) || !self.attribute(value, &Scope::default(), false, self.depth, false)
            {
                return None;
            }
        }
        if !consume(&mut input, &[RustKeyword::MACRO_RULES, "!", name, "{"]) {
            return None;
        }
        if !group(&mut input, "(", ")")?.is_empty() || !consume(&mut input, &["=", ">"]) {
            return None;
        }
        let body = group(&mut input, "{", "}")?;
        let _ = consume(&mut input, &[";"]);
        if !consume(&mut input, &["}"]) || !input.is_empty() {
            return None;
        }
        self.charge(body.len().checked_mul(2)?)?;
        let mut modules = Vec::new();
        let mut exports = Vec::new();
        let mut names = BTreeSet::new();
        items(body, self.depth, |item| {
            self.public_imports(item, false, &mut |range, name, path, _| {
                exports.push((range, name, path));
                Some(())
            })?;
            if let Some((range, name, default_path, paths)) = self.definition_module(item) {
                if !names.insert(name.clone()) {
                    return None;
                }
                modules.push((range, name, default_path, paths));
            }
            Some(())
        })?;
        for (binding, name, path) in exports {
            if binding.start < range.start || binding.end > range.end {
                return None;
            }
            export(binding, name, path)?;
        }
        for (module, name, default_path, paths) in modules {
            if module.start < range.start || module.end > range.end {
                return None;
            }
            callback(module, &name, default_path, &paths)?;
        }
        Some(())
    }

    pub(super) fn definition_prefix(&self, range: ByteRange) -> Option<()> {
        if range.start == range.end {
            return Some(());
        }
        let tokens = self.range(range)?;
        let mut input = tokens.as_slice();
        while consume(&mut input, &["#"]) {
            if consume(&mut input, &["!"]) {
                return None;
            }
            let value = group(&mut input, "[", "]")?;
            if !matches!(
                value.first(),
                Some(&RustAttribute::CFG | &RustAttribute::DOC)
            ) || !self.attribute(value, &Scope::default(), false, self.depth, false)
            {
                return None;
            }
        }
        input.is_empty().then_some(())
    }

    pub(super) fn public_imports(
        &self,
        item: &[&str],
        allow_restricted: bool,
        callback: &mut dyn FnMut(ByteRange, String, Vec<String>, Option<ByteRange>) -> Option<()>,
    ) -> Option<()> {
        let mut input = item;
        while consume(&mut input, &["#"]) {
            if consume(&mut input, &["!"]) {
                return Some(());
            }
            let value = group(&mut input, "[", "]")?;
            if !self.attribute(value, &Scope::default(), false, self.depth, false) {
                return Some(());
            }
        }
        if input.first() != Some(&RustKeyword::PUB) {
            return Some(());
        }
        let prefix = input;
        visibility(&mut input)?;
        let consumed = prefix.len().checked_sub(input.len())?;
        let visibility = if consumed > 1 {
            if !allow_restricted {
                return Some(());
            }
            Some(self.module_range(&prefix[..consumed])?)
        } else {
            None
        };
        if !consume(&mut input, &[RustKeyword::USE]) {
            return Some(());
        }
        let range = self.module_range(item)?;
        let mut names = BTreeSet::new();
        let mut exports = Vec::new();
        imports_path(
            &mut input,
            &[],
            &mut names,
            self.depth,
            &mut |name, path| {
                let bytes = path
                    .iter()
                    .try_fold(name.len(), |bytes, value| bytes.checked_add(value.len()))?;
                self.charge(bytes)?;
                exports.push((name, path));
                Some(())
            },
        )?;
        if !consume(&mut input, &[";"]) || !input.is_empty() {
            return None;
        }
        for (name, path) in exports {
            if let Some(visibility) = visibility {
                self.charge(usize::try_from(visibility.end.checked_sub(visibility.start)?).ok()?)?;
            }
            callback(range, name, path, visibility)?;
        }
        Some(())
    }

    fn definition_module(
        &self,
        mut input: &[&str],
    ) -> Option<(ByteRange, String, bool, Vec<rift_core::ProjectPath>)> {
        let mut default_path = true;
        let mut paths = Vec::new();
        while consume(&mut input, &["#"]) {
            if consume(&mut input, &["!"]) {
                return None;
            }
            let value = group(&mut input, "[", "]")?;
            if !self.definition_attribute(value, &mut default_path, &mut paths) {
                return None;
            }
        }
        visibility(&mut input)?;
        let module = input;
        if !consume(&mut input, &[RustKeyword::MOD]) {
            return None;
        }
        let name = identifier(&mut input)?;
        if !consume(&mut input, &[";"]) || !input.is_empty() {
            return None;
        }
        Some((self.module_range(module)?, name, default_path, paths))
    }

    fn definition_attribute(
        &self,
        input: &[&str],
        default_path: &mut bool,
        paths: &mut Vec<rift_core::ProjectPath>,
    ) -> bool {
        let (conditional, value) = match input {
            [RustAttribute::PATH, "=", value] => (false, *value),
            [RustAttribute::CFG_ATTR, "(", body @ .., ")"] => {
                let mut nested = 0_usize;
                let Some(split) = body.iter().position(|token| {
                    match *token {
                        "(" => nested += 1,
                        ")" => nested = nested.saturating_sub(1),
                        _ => {}
                    }
                    *token == "," && nested == 0
                }) else {
                    return false;
                };
                if super::cfg(&body[..split], false, self.depth).is_none() {
                    return false;
                }
                let [RustAttribute::PATH, "=", value] = &body[split + 1..] else {
                    return body.get(split + 1) == Some(&RustAttribute::DOC)
                        && self.attribute(input, &Scope::default(), false, self.depth, false);
                };
                (true, *value)
            }
            [
                RustAttribute::CFG
                | RustAttribute::DOC
                | RustAttribute::ALLOW
                | RustAttribute::WARN
                | RustAttribute::DENY
                | RustAttribute::FORBID
                | RustAttribute::DEPRECATED,
                ..,
            ] => {
                return self.attribute(input, &Scope::default(), false, self.depth, false);
            }
            _ => return false,
        };
        if !paths.is_empty() {
            return false;
        }
        let Some(path) = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
        else {
            return false;
        };
        if path.is_empty()
            || path.contains('\\')
            || path.len() > rift_core::constants::PROJECT_PATH_BYTES_MAX
        {
            return false;
        }
        let Ok(path) = rift_core::ProjectPath::new(path) else {
            return false;
        };
        paths.push(path);
        *default_path = conditional;
        true
    }

    pub(super) fn item_modules(
        &self,
        range: ByteRange,
        scope: &mut Scope,
        library: bool,
        modules: &[ByteRange],
        mut callback: impl FnMut(ByteRange, &Scope) -> Option<()>,
    ) -> Option<()> {
        let tokens = self.range(range)?;
        let mut admitted = |range, scope: &Scope| {
            self.charge(modules.len())?;
            if modules.contains(&range) {
                callback(range, scope)?;
            }
            Some(())
        };
        let mut callbacks: Modules<'_> = Some(&mut admitted);
        self.item_tokens(&tokens, scope, library, self.depth, true, &mut callbacks)
    }

    /// Only item invocations can pass declarations on to the module callback.
    pub(super) fn inline_modules(
        &self,
        range: ByteRange,
        scope: &mut Scope,
        library: bool,
    ) -> Option<Vec<(String, Scope)>> {
        let tokens = self.range(range)?;
        let mut input = tokens.as_slice();
        let name = identifier(&mut input)?;
        if scope.get(&name) != Some(&true) || !consume(&mut input, &["!"]) {
            return None;
        }
        let mut names = Vec::new();
        let mut collect = |module, at: &Scope| {
            let item = self.range(module)?;
            let mut plain = item.as_slice();
            if !consume(&mut plain, &[RustKeyword::MOD]) {
                return None;
            }
            names.push((identifier(&mut plain)?, at.clone()));
            Some(())
        };
        let mut modules: Modules<'_> = Some(&mut collect);
        self.item_tokens(&tokens, scope, library, self.depth, true, &mut modules)?;
        Some(names)
    }

    fn module_range(&self, input: &[&str]) -> Option<ByteRange> {
        self.charge(self.rows.len().checked_add(input.len())?)?;
        let first = input.first()?;
        let start = self
            .rows
            .iter()
            .position(|(_, token)| std::ptr::eq(*token, *first))?;
        let end = start.checked_add(input.len())?;
        let rows = self.rows.get(start..end)?;
        if !rows
            .iter()
            .zip(input)
            .all(|((_, row), token)| std::ptr::eq(*row, *token))
        {
            return None;
        }
        Some(ByteRange {
            start: rows.first()?.0.start,
            end: rows.last()?.0.end,
        })
    }

    pub(super) fn effects(&self, range: ByteRange, scope: &mut Scope, library: bool) -> Option<()> {
        let tokens = self.range(range)?;
        if self.inert_item(range) {
            return Some(());
        }
        self.item_tokens(&tokens, scope, library, self.depth, false, &mut None)
    }

    pub(super) fn compile_error(&self, range: ByteRange, scope: &Scope, library: bool) -> bool {
        let Some(tokens) = self.range(range) else {
            return false;
        };
        compile_error_tokens(&tokens)
            && self.implicit_prelude(RustMacroName::COMPILE_ERROR, scope, library)
    }

    /// Whether `name` is the standard prelude macro in a checked library build, where
    /// every `cfg` predicate has a known answer.
    fn implicit_prelude(&self, name: &str, scope: &Scope, library: bool) -> bool {
        library && self.standard_prelude(name, scope)
    }

    /// Whether `name` is the standard prelude macro here: no item of the file and no
    /// textual scope binds the name, and the file keeps the standard prelude.
    fn standard_prelude(&self, name: &str, scope: &Scope) -> bool {
        if !self.complete
            || !scope.complete
            || self.bindings.contains(name)
            || scope.contains_key(name)
            || self.charge(self.rows.len()).is_none()
        {
            return false;
        }
        !self.rows.iter().any(|(range, token)| {
            [RustAttribute::NO_STD, RustAttribute::NO_IMPLICIT_PRELUDE].contains(token)
                && !within(&self.bodies, *range)
        })
    }

    fn cfg(
        &self,
        input: &mut &[&str],
        scope: &Scope,
        library: bool,
        depth: usize,
        validate: bool,
    ) -> Option<()> {
        if !consume(input, &[RustMacroName::CFG, "!"]) {
            return None;
        }
        let predicate = group(input, "(", ")")?;
        self.charge(predicate.len().checked_mul(depth)?)?;
        super::cfg(predicate, library, depth)?;
        if self.bindings.contains(RustMacroName::CFG) || scope.contains_key(RustMacroName::CFG) {
            return None;
        }
        (!validate || self.implicit_prelude(RustMacroName::CFG, scope, library)).then_some(())
    }

    fn item_tokens(
        &self,
        tokens: &[&str],
        scope: &mut Scope,
        library: bool,
        depth: usize,
        validate: bool,
        modules: &mut Modules<'_>,
    ) -> Option<()> {
        if depth == 0 {
            return None;
        }
        let mut input = tokens;
        let mut exported = false;
        while consume(&mut input, &["#"]) {
            let _ = consume(&mut input, &["!"]);
            let value = group(&mut input, "[", "]")?;
            if value == [RustAttribute::MACRO_EXPORT] && !exported {
                exported = true;
            } else if !self.attribute(value, scope, library, depth, validate) {
                return None;
            }
        }
        if input.is_empty() {
            return Some(());
        }
        visibility(&mut input)?;
        if exported && !input.starts_with(&[RustKeyword::MACRO_RULES, "!"]) {
            return None;
        }
        if input.first() == Some(&RustKeyword::USE) {
            for name in named_imports(input, depth)? {
                scope.insert(name, false);
            }
            return Some(());
        }
        if consume(&mut input, &[RustKeyword::MACRO_RULES, "!"]) {
            let name = identifier(&mut input)?;
            group(&mut input, "{", "}")?;
            let _ = consume(&mut input, &[";"]);
            if !input.is_empty() {
                return None;
            }
            scope.define_textual(name);
            return Some(());
        }
        let module = input;
        if consume(&mut input, &[RustKeyword::MOD]) {
            identifier(&mut input)?;
            if !consume(&mut input, &[";"]) || !input.is_empty() {
                return None;
            }
            if let Some(callback) = modules {
                callback(self.module_range(module)?, scope)?;
            }
            return Some(());
        }
        if compile_error_tokens(input) {
            let name = RustMacroName::COMPILE_ERROR;
            if self.bindings.contains(name) || scope.contains_key(name) {
                return None;
            }
            if !validate {
                return Some(());
            }
            return self.implicit_prelude(name, scope, library).then_some(());
        }
        let mut probe = input;
        if let Some(name) = identifier(&mut probe)
            && consume(&mut probe, &["!"])
        {
            if scope.get(&name) != Some(&true) {
                return None;
            }
            let body = group(&mut probe, "{", "}")?;
            let _ = consume(&mut probe, &[";"]);
            if !probe.is_empty() {
                return None;
            }
            return self.body(body, scope, library, depth - 1, validate, modules);
        }
        if ![
            RustKeyword::MOD,
            RustKeyword::FN,
            RustKeyword::IMPL,
            RustKeyword::STRUCT,
            RustKeyword::ENUM,
            RustKeyword::UNION,
            RustKeyword::TRAIT,
            RustKeyword::TYPE,
            RustKeyword::CONST,
            RustKeyword::STATIC,
            RustKeyword::UNSAFE,
            RustKeyword::ASYNC,
        ]
        .contains(input.first()?)
        {
            return None;
        }
        if input.first() == Some(&RustKeyword::FN)
            && self
                .function(input, scope, library, depth, validate)
                .is_some()
        {
            return Some(());
        }
        self.ordinary(input, scope, library, depth, validate, false)
    }

    fn function(
        &self,
        input: &[&str],
        scope: &Scope,
        library: bool,
        depth: usize,
        validate: bool,
    ) -> Option<()> {
        self.charge(input.len())?;
        let start = input.iter().position(|token| *token == "{")?;
        let range = self.module_range(input)?;
        let width = usize::try_from(range.end.checked_sub(range.start)?).ok()?;
        if !rift_syntax::SyntaxDocument::function_header(&input[..start], (self.rows.len(), width))
        {
            return None;
        }
        let mut tail = &input[start..];
        let body = group(&mut tail, "{", "}")?;
        if !tail.is_empty() {
            return None;
        }
        let mut local = scope.clone();
        self.local_imports(body, &mut local, depth)?;
        self.ordinary(body, &local, library, depth.checked_sub(1)?, validate, true)
    }

    fn local_imports(&self, mut input: &[&str], scope: &mut Scope, depth: usize) -> Option<()> {
        self.charge(input.len())?;
        while !input.is_empty() {
            if consume(&mut input, &[RustKeyword::USE]) {
                let mut bindings = BTreeSet::new();
                imports(&mut input, None, &mut bindings, depth)?;
                if !consume(&mut input, &[";"]) {
                    return None;
                }
                for name in bindings {
                    scope.insert(name, false);
                }
            } else {
                input = &input[1..];
            }
        }
        Some(())
    }

    fn panic(
        &self,
        input: &mut &[&str],
        scope: &Scope,
        library: bool,
        depth: usize,
        validate: bool,
    ) -> Option<()> {
        if !consume(input, &[RustMacroName::PANIC, "!"])
            || self.bindings.contains(RustMacroName::PANIC)
            || scope.contains_key(RustMacroName::PANIC)
            || (validate && !self.implicit_prelude(RustMacroName::PANIC, scope, library))
        {
            return None;
        }
        let (open, close) = match input.first().copied()? {
            "(" => ("(", ")"),
            "[" => ("[", "]"),
            "{" => ("{", "}"),
            _ => return None,
        };
        let arguments = group(input, open, close)?;
        self.ordinary(
            arguments,
            scope,
            library,
            depth.checked_sub(1)?,
            validate,
            true,
        )
    }

    fn ordinary(
        &self,
        mut input: &[&str],
        scope: &Scope,
        library: bool,
        depth: usize,
        validate: bool,
        local: bool,
    ) -> Option<()> {
        self.charge(input.len())?;
        let mut previous = None;
        while !input.is_empty() {
            if consume(&mut input, &["#"]) {
                let _ = consume(&mut input, &["!"]);
                let value = group(&mut input, "[", "]")?;
                if !self.attribute(value, scope, library, depth, validate) {
                    return None;
                }
            } else {
                if local && consume(&mut input, &[RustKeyword::USE]) {
                    let mut bindings = BTreeSet::new();
                    imports(&mut input, None, &mut bindings, depth)?;
                    if !consume(&mut input, &[";"]) {
                        return None;
                    }
                    previous = None;
                    continue;
                }
                if local && input.starts_with(&[RustMacroName::PANIC, "!"]) {
                    if previous == Some(":") {
                        return None;
                    }
                    self.panic(&mut input, scope, library, depth, validate)?;
                    previous = Some(")");
                    continue;
                }
                if input.starts_with(&[RustMacroName::CFG, "!", "("]) {
                    if previous == Some(":") {
                        return None;
                    }
                    self.cfg(&mut input, scope, library, depth, validate)?;
                    previous = Some(")");
                    continue;
                }
                if input[0] == "!"
                    && input
                        .get(1)
                        .is_some_and(|token| ["(", "[", "{"].contains(token))
                {
                    return None;
                }
                if [
                    RustKeyword::MACRO_RULES,
                    RustAttribute::MACRO_EXPORT,
                    RustKeyword::USE,
                    RustKeyword::EXTERN,
                    RustKeyword::MOD,
                ]
                .contains(&input[0])
                    && input.len() != 1
                {
                    return None;
                }
                previous = Some(input[0]);
                input = &input[1..];
            }
        }
        Some(())
    }

    fn body(
        &self,
        input: &[&str],
        scope: &mut Scope,
        library: bool,
        depth: usize,
        validate: bool,
        modules: &mut Modules<'_>,
    ) -> Option<()> {
        if depth == 0 {
            return None;
        }
        self.charge(input.len().checked_mul(2)?)?;
        items(input, depth, |item| {
            self.item_tokens(item, scope, library, depth - 1, validate, modules)
        })
    }
}

/// Whether one module item only imports the standard library `thread_local` macro.
fn standard_thread_local_import(mut input: &[&str]) -> bool {
    if consume(&mut input, &["#", "[", RustAttribute::MACRO_USE, "]"])
        || consume(
            &mut input,
            &[
                "#",
                "[",
                RustAttribute::MACRO_USE,
                "(",
                RustMacroName::THREAD_LOCAL,
                ")",
                "]",
            ],
        )
    {
        return visibility(&mut input).is_some()
            && input
                == [
                    RustKeyword::EXTERN,
                    RustKeyword::CRATE,
                    RustStdName::STD,
                    ";",
                ];
    }
    visibility(&mut input).is_some()
        && consume(&mut input, &[RustKeyword::USE])
        && (consume(&mut input, &[":", ":", RustStdName::STD])
            || consume(&mut input, &[RustStdName::STD]))
        && input == [":", ":", RustMacroName::THREAD_LOCAL, ";"]
}

/// The static declarations of one `thread_local` invocation item, in the forms the
/// standard library macro accepts. `Some(true)` when the item names the macro without a
/// path, `Some(false)` through the `std` crate.
pub(super) fn thread_local_statics(mut input: &[&str], depth: usize) -> Option<bool> {
    let bare = !consume(&mut input, &[":", ":", RustStdName::STD, ":", ":"])
        && !consume(&mut input, &[RustStdName::STD, ":", ":"]);
    if !consume(&mut input, &[RustMacroName::THREAD_LOCAL, "!"]) {
        return None;
    }
    let close = match *input.first()? {
        "{" => "}",
        "(" => ")",
        "[" => "]",
        _ => return None,
    };
    let open = *input.first()?;
    let body = group(&mut input, open, close)?;
    if !input.is_empty() && input != [";"] {
        return None;
    }
    // Nested macro calls and metavariables could produce other items.
    if body.iter().any(|token| ["!", "$"].contains(token)) {
        return None;
    }
    items(body, depth, |mut declaration| {
        while consume(&mut declaration, &["#"]) {
            let supported = match group(&mut declaration, "[", "]")? {
                [RustAttribute::DOC, ..] => true,
                [lint, "(", .., ")"] => [
                    RustAttribute::ALLOW,
                    RustAttribute::WARN,
                    RustAttribute::DENY,
                    RustAttribute::FORBID,
                    RustAttribute::EXPECT,
                ]
                .contains(lint),
                _ => false,
            };
            if !supported {
                return None;
            }
        }
        visibility(&mut declaration)?;
        if !consume(&mut declaration, &[RustKeyword::STATIC]) {
            return None;
        }
        identifier(&mut declaration)?;
        if !consume(&mut declaration, &[":"]) {
            return None;
        }
        let declaration = declaration.strip_suffix(&[";"]).unwrap_or(declaration);
        let equals = declaration.iter().position(|token| *token == "=")?;
        let mut initializer = &declaration[equals + 1..];
        if equals == 0 || initializer.is_empty() {
            return None;
        }
        if consume(&mut initializer, &[RustKeyword::CONST]) {
            group(&mut initializer, "{", "}")?;
            return initializer.is_empty().then_some(());
        }
        Some(())
    })?;
    Some(bare)
}

fn compile_error_tokens(mut input: &[&str]) -> bool {
    if identifier(&mut input).as_deref() != Some(RustMacroName::COMPILE_ERROR)
        || !consume(&mut input, &["!"])
    {
        return false;
    }
    let Some((open, close)) = input.first().and_then(|token| match *token {
        "(" => Some(("(", ")")),
        "{" => Some(("{", "}")),
        _ => None,
    }) else {
        return false;
    };
    let Some([message]) = group(&mut input, open, close) else {
        return false;
    };
    let _ = consume(&mut input, &[";"]);
    input.is_empty() && message.starts_with('"') && message.ends_with('"')
}

pub(super) fn items<'a>(
    mut input: &[&'a str],
    depth: usize,
    mut callback: impl FnMut(&[&'a str]) -> Option<()>,
) -> Option<()> {
    if depth == 0 {
        return None;
    }
    while !input.is_empty() {
        let semicolon = constant(input)?;
        let mut groups = Vec::new();
        let mut end = None;
        for (index, token) in input.iter().enumerate() {
            match *token {
                "(" => groups.push(")"),
                "[" => groups.push("]"),
                "{" => groups.push("}"),
                ")" | "]" | "}" => {
                    if groups.pop() != Some(*token) {
                        return None;
                    }
                    if !semicolon
                        && groups.is_empty()
                        && *token == "}"
                        && input.get(index + 1) != Some(&";")
                    {
                        end = Some(index + 1);
                        break;
                    }
                }
                ";" if groups.is_empty() => {
                    end = Some(index + 1);
                    break;
                }
                _ => {}
            }
            if groups.len() > depth {
                return None;
            }
        }
        let end = end?;
        callback(&input[..end])?;
        input = &input[end..];
    }
    Some(())
}

fn constant(mut input: &[&str]) -> Option<bool> {
    while consume(&mut input, &["#"]) {
        let _ = consume(&mut input, &["!"]);
        group(&mut input, "[", "]")?;
    }
    visibility(&mut input)?;
    if !consume(&mut input, &[RustKeyword::CONST]) || input.first() == Some(&RustKeyword::FN) {
        return Some(false);
    }
    if !consume(&mut input, &[RustKeyword::PLACEHOLDER]) {
        identifier(&mut input)?;
    }
    Some(consume(&mut input, &[":"]))
}

pub(super) fn visibility(input: &mut &[&str]) -> Option<()> {
    if consume(input, &[RustKeyword::PUB]) && input.first() == Some(&"(") {
        let value = group(input, "(", ")")?;
        if value.is_empty()
            || value.iter().any(|token| {
                ![
                    RustKeyword::CRATE,
                    RustKeyword::SELF_VALUE,
                    RustKeyword::SUPER,
                    RustKeyword::IN,
                    ":",
                ]
                .contains(token)
                    && !super::super::crate_name_is_valid(token)
            })
        {
            return None;
        }
    }
    Some(())
}

fn identifier(input: &mut &[&str]) -> Option<String> {
    let raw = consume(input, &["r", "#"]);
    let token = input.first()?;
    let name = if raw {
        super::super::source_identifier(&format!("r#{token}"))?
    } else {
        super::super::source_identifier(token)?
    };
    *input = &input[1..];
    Some(name)
}

/// The function bodies of `file` outside its crate-level macro calls. A macro receives the
/// body of a function in its call as tokens and can use them in any way.
fn written_bodies(file: &SelectedFile<'_>) -> Vec<ByteRange> {
    let calls = file.syntax.macro_invocations().unwrap_or_default();
    let calls = calls.iter().map(|(range, _, _)| *range).collect::<Vec<_>>();
    let mut bodies = super::function_bodies(file);
    bodies.retain(|body| !within(&calls, *body));
    bodies
}

/// The macros defined in `bodies` that `macro_export` makes names of the crate root.
fn exported_macros(file: &SelectedFile<'_>, bodies: &[ByteRange]) -> BTreeSet<String> {
    let macros = file.syntax.symbols().iter().filter(|symbol| {
        symbol.kind == RustSymbolKind::MACRO
            && symbol.visibility.as_deref() == Some(RustKeyword::PUB)
            && within(bodies, symbol.item_range)
    });
    macros.map(|symbol| symbol.name.clone()).collect()
}

/// Whether one of the sorted disjoint `outer` ranges encloses `range`.
fn within(outer: &[ByteRange], range: ByteRange) -> bool {
    let end = outer.partition_point(|outer| outer.start <= range.start);
    outer[..end]
        .last()
        .is_some_and(|outer| outer.encloses(range))
}

/// Exact names an ordinary, fully bounded use item can introduce.
pub(super) fn named_imports(mut input: &[&str], depth: usize) -> Option<BTreeSet<String>> {
    if !consume(&mut input, &[RustKeyword::USE]) {
        return None;
    }
    let mut bindings = BTreeSet::new();
    imports(&mut input, None, &mut bindings, depth)?;
    (consume(&mut input, &[";"]) && input.is_empty()).then_some(bindings)
}

fn imports(
    input: &mut &[&str],
    parent: Option<&str>,
    names: &mut BTreeSet<String>,
    depth: usize,
) -> Option<()> {
    let path = parent.map(|name| vec![name.to_owned()]).unwrap_or_default();
    imports_path(input, &path, names, depth, &mut |_, _| Some(()))
}

fn imports_path(
    input: &mut &[&str],
    parent: &[String],
    names: &mut BTreeSet<String>,
    depth: usize,
    callback: &mut dyn FnMut(String, Vec<String>) -> Option<()>,
) -> Option<()> {
    if depth == 0 {
        return None;
    }
    let absolute = consume(input, &[":", ":"]);
    let mut path = if absolute {
        Vec::new()
    } else {
        parent.to_vec()
    };
    loop {
        if consume(input, &["*"]) {
            return None;
        }
        if input.first() == Some(&"{") {
            let mut body = group(input, "{", "}")?;
            while !body.is_empty() {
                imports_path(&mut body, &path, names, depth - 1, callback)?;
                if !body.is_empty() && !consume(&mut body, &[","]) {
                    return None;
                }
            }
            return Some(());
        }
        let name = identifier(input)?;
        if name == RustKeyword::SELF_VALUE && !input.starts_with(&[":", ":"]) {
            path.last()?;
        } else {
            path.push(name);
        }
        if !consume(input, &[":", ":"]) {
            break;
        }
    }
    let mut name = path.last()?.clone();
    if consume(input, &[RustKeyword::AS]) {
        if consume(input, &[RustKeyword::PLACEHOLDER]) {
            return Some(());
        }
        name = identifier(input)?;
    }
    names.insert(name.clone());
    callback(name, path)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use rift_core::ProjectPath;
    use rift_syntax::{ByteRange, RustSyntaxProvider, SyntaxLimits, SyntaxProvider, SyntaxSource};

    use super::{Scope, SelectedFile, Tokens};

    fn with_tokens(source: &str, check: impl FnOnce(&Tokens<'_>)) {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::with_tokens").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let path = ProjectPath::new("src/lib.rs").expect("original file path");
        let facts = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("original Rust syntax")
            .into_facts();
        let file = SelectedFile {
            path: &path,
            source,
            syntax: &facts,
            identity: fixture_file_key_1.clone(),
        };
        let tokens = Tokens::new(&file, None).expect("original complete source ranges");
        check(&tokens);
    }

    fn whole(source: &str) -> ByteRange {
        ByteRange {
            start: 0,
            end: u64::try_from(source.len()).expect("bounded source"),
        }
    }

    #[test]
    fn complete_import_bindings_keep_alias_raw_self_and_underscore_names() {
        with_tokens(
            "use other::{Debug as Compass, r#Copy as Pointer, nested::{self as Namespace, Entry}}; use other::Clone as _; use crate::root::{self, Value}; use self::doc::os;",
            |tokens| {
                assert!(tokens.complete);
                assert_eq!(
                    tokens.bindings,
                    BTreeSet::from(
                        [
                            "Compass",
                            "Pointer",
                            "Namespace",
                            "Entry",
                            "root",
                            "Value",
                            "os"
                        ]
                        .map(str::to_owned)
                    )
                );
                assert!(tokens.attribute(
                    &["derive", "(", "Debug", ",", "Copy", ",", "Clone", ")"],
                    &Scope::default(),
                    true,
                    20,
                    true
                ));
            },
        );
        for source in [
            "use other::Debug;",
            "use other::r#Debug;",
            "use other::Pointer as Debug;",
            "use other::{nested::{Debug}};",
        ] {
            with_tokens(source, |tokens| {
                assert!(tokens.bindings.contains("Debug"), "{source}");
                assert!(!tokens.attribute(
                    &["derive", "(", "Debug", ")"],
                    &Scope::default(),
                    true,
                    20,
                    true
                ));
            });
        }
    }

    #[test]
    fn macro_named_token_ranges_use_whole_body_for_literal_import_bindings() {
        with_tokens(
            "cfg_rt! { use self::doc::os; use other::Debug as Compass; }",
            |tokens| {
                assert!(tokens.complete);
                assert_eq!(
                    tokens.bindings,
                    BTreeSet::from(["os".to_owned(), "Compass".to_owned()])
                );
            },
        );
        with_tokens("cfg_rt! { use other::Debug; }", |tokens| {
            assert!(tokens.bindings.contains("Debug"));
            assert!(!tokens.attribute(
                &["derive", "(", "Debug", ")"],
                &Scope::default(),
                true,
                20,
                true
            ));
        });
    }

    #[test]
    fn complete_derive_proof_refuses_glob_unknown_later_and_qualified_names() {
        for source in [
            "use other::*;",
            "#[macro_use] extern crate other;",
            "extern crate other as alias;",
            "#[custom] struct Neighbor;",
            "#[derive(Debug)] struct Neighbor; use other::Debug;",
        ] {
            with_tokens(source, |tokens| {
                assert!(
                    !tokens.attribute(
                        &["derive", "(", "Debug", ")"],
                        &Scope::default(),
                        true,
                        20,
                        true
                    ),
                    "{source}"
                );
            });
        }
        with_tokens("struct Neighbor;", |tokens| {
            assert!(!tokens.attribute(
                &["derive", "(", "Debug", ")"],
                &Scope::default(),
                false,
                20,
                true
            ));
            assert!(!tokens.attribute(
                &["derive", "(", "other", ":", ":", "Debug", ")"],
                &Scope::default(),
                true,
                20,
                true
            ));
            assert!(!tokens.attribute(
                &["derive", "(", "Synthetic", ")"],
                &Scope::default(),
                true,
                20,
                true
            ));
        });
    }

    #[test]
    fn unknown_scope_stays_unknown_after_clone_and_later_known_definition() {
        with_tokens("struct Neighbor;", |tokens| {
            let mut scope = Scope::default();
            scope.insert("cfg_rt".to_owned(), true);
            scope.clear();
            let mut cloned = scope.clone();
            cloned.insert("cfg_rt".to_owned(), true);
            assert_eq!(cloned.get("cfg_rt"), Some(&true));
            assert!(!cloned.complete);
            assert!(!tokens.attribute(&["derive", "(", "Debug", ")"], &cloned, true, 20, true));
        });
    }

    #[test]
    fn original_mixed_items_keep_literal_lifetime_character_and_comment_effects() {
        let source = "impl Timer { fn poll<'a>(&self) { let _ = '\''; let _ = r#\"unknown! { use other::Debug; }\"#; /* unknown! {} */ 'label: loop { break 'label; } } }";
        with_tokens(source, |tokens| {
            let mut scope = Scope::default();
            scope.insert("cfg_rt".to_owned(), true);
            assert!(tokens.item(whole(source), &mut scope, true).is_some());
            assert_eq!(scope.get("cfg_rt"), Some(&true));
            assert!(scope.complete);
        });
        for source in [
            "impl Timer { fn poll(&self) { unknown! {}; } }",
            "impl Timer { fn poll(&self) { macro_rules! cfg_rt { () => {}; } } }",
            "impl Timer { fn poll(&self) { use other::Debug; } }",
        ] {
            with_tokens(source, |tokens| {
                assert!(
                    tokens
                        .item(whole(source), &mut Scope::default(), true)
                        .is_none(),
                    "{source}"
                );
            });
        }
    }

    #[test]
    fn literal_definition_and_import_shadow_existing_macro_without_restoring_unknown_scope() {
        for source in [
            "macro_rules! cfg_rt { () => {}; }",
            "use other::Macro as cfg_rt;",
        ] {
            with_tokens(source, |tokens| {
                let mut scope = Scope::default();
                scope.insert("cfg_rt".to_owned(), true);
                assert!(tokens.item(whole(source), &mut scope, true).is_some());
                assert_eq!(scope.get("cfg_rt"), Some(&false));
            });
        }
        with_tokens(
            "#[macro_export] macro_rules! Debug { () => {}; }",
            |tokens| {
                assert!(tokens.complete);
                assert!(tokens.bindings.contains("Debug"));
                let mut scope = Scope::default();
                assert!(
                    tokens
                        .item(
                            whole("#[macro_export] macro_rules! Debug { () => {}; }"),
                            &mut scope,
                            true
                        )
                        .is_some()
                );
                assert_eq!(scope.get("Debug"), Some(&false));
                assert!(!tokens.attribute(&["derive", "(", "Debug", ")"], &scope, true, 20, true));
            },
        );
    }
    #[test]
    fn exported_literal_macro_binding_keeps_body_opaque_without_invocation() {
        let source =
            "#[macro_export] macro_rules! api { () => { use synthetic::Debug; unknown! {}; } }";
        with_tokens(source, |tokens| {
            assert!(tokens.complete);
            assert_eq!(tokens.bindings, BTreeSet::from(["api".to_owned()]));
            let mut scope = Scope::default();
            assert!(tokens.item(whole(source), &mut scope, true).is_some());
            assert_eq!(scope.get("api"), Some(&false));
            assert!(tokens.attribute(&["derive", "(", "Debug", ")"], &scope, true, 20, true));
        });
    }

    #[test]
    fn exported_macro_attribute_refuses_unknown_misattached_and_inner_macro_forms() {
        let source = "#[macro_export(local_inner_macros)] macro_rules! api { () => {}; }";
        with_tokens(source, |tokens| {
            assert!(tokens.complete);
            assert_eq!(tokens.bindings, BTreeSet::from(["api".to_owned()]));
            assert!(
                tokens
                    .item(whole(source), &mut Scope::default(), true)
                    .is_none()
            );
        });
        for source in [
            "#[macro_export] struct Item;",
            "#[proc_macro] macro_rules! api { () => {}; }",
            "#[custom] #[macro_export] macro_rules! api { () => {}; }",
        ] {
            with_tokens(source, |tokens| {
                assert!(!tokens.complete, "{source}");
                assert!(
                    tokens
                        .item(whole(source), &mut Scope::default(), true)
                        .is_none(),
                    "{source}"
                );
            });
        }
    }
    #[test]
    fn literal_diagnostic_requires_complete_library_scope_and_implicit_prelude() {
        for source in [
            "compile_error!(\"message\");",
            "compile_error! { \"message\" }",
        ] {
            with_tokens(source, |tokens| {
                assert!(
                    tokens
                        .effects(whole(source), &mut Scope::default(), true)
                        .is_some()
                );
                assert!(tokens.compile_error(whole(source), &Scope::default(), true));
                assert!(!tokens.compile_error(whole(source), &Scope::default(), false));
                let mut unknown = Scope::default();
                unknown.clear();
                assert!(!tokens.compile_error(whole(source), &unknown, true));
            });
        }
    }

    #[test]
    fn literal_diagnostic_refuses_shadow_prelude_changes_and_computed_messages() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::literal_diagnostic_refuses_shadow_prelude_changes_and_computed_messages"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        for source in [
            "#![no_std] compile_error!(\"message\");",
            "#![no_implicit_prelude] compile_error!(\"message\");",
            "#![cfg_attr(feature=\"bare\", no_std)] compile_error!(\"message\");",
            "use other::Macro as compile_error; compile_error!(\"message\");",
            "use other::*; compile_error!(\"message\");",
            "macro_rules! compile_error { () => {}; } compile_error!(\"message\");",
        ] {
            let path = ProjectPath::new("src/lib.rs").expect("original source path");
            let facts = RustSyntaxProvider::default()
                .analyze(
                    SyntaxSource {
                        path: &path,
                        text: source,
                        identity: Some(&fixture_file_key_1),
                    },
                    SyntaxLimits::default(),
                )
                .expect("original source")
                .into_facts();
            let file = SelectedFile {
                path: &path,
                source,
                syntax: &facts,
                identity: fixture_file_key_1.clone(),
            };
            let allowed = Tokens::new(&file, None).is_some_and(|tokens| {
                let (range, _, _) = facts
                    .macro_invocations()
                    .expect("captured invocations")
                    .last()
                    .expect("literal diagnostic");
                tokens.compile_error(*range, &Scope::default(), true)
            });
            assert!(!allowed, "{source}");
        }
        for tokens in [
            &[
                "other",
                ":",
                ":",
                "compile_error",
                "!",
                "(",
                "\"message\"",
                ")",
            ][..],
            &[
                "compile_error",
                "!",
                "(",
                "concat",
                "!",
                "(",
                "\"message\"",
                ")",
                ")",
            ][..],
            &["compile_error", "!", "(", "message", ")"][..],
        ] {
            assert!(!super::compile_error_tokens(tokens));
        }
    }

    #[test]
    fn literal_definition_after_many_visits_keeps_the_module() {
        let source = "macro_rules! crate_root { () => { pub mod de; }; }";
        with_tokens(source, |tokens| {
            let limits = SyntaxLimits::default();
            tokens
                .work
                .set(limits.syntax_elements_max() * limits.syntax_depth_max());
            let mut names = Vec::new();
            tokens
                .definition_modules(whole(source), "crate_root", |_, name, _, _| {
                    names.push(name.to_owned());
                    Some(())
                })
                .expect("complete module list");
            assert_eq!(names, ["de"]);
        });
    }

    #[test]
    fn literal_definition_callbacks_refuse_work_overflow() {
        let source = "macro_rules! crate_root { () => { pub mod de; }; }";
        with_tokens(source, |tokens| {
            tokens.work.set(usize::MAX);
            assert!(
                tokens
                    .definition_modules(whole(source), "crate_root", |_, _, _, _| panic!(
                        "work overflow cannot call back"
                    ))
                    .is_none()
            );
        });
    }

    #[test]
    fn constant_items_keep_full_initializer_and_following_scope_effects() {
        let original = "cfg_rt! { #[cfg(feature=\"rt\")] pub(crate) const BOX_FUTURE_THRESHOLD: usize = if true { 2048 } else { 16384 }; use other::Debug; pub mod runtime; }";
        for source in [original.to_owned(), original.replace(' ', "\r\n")] {
            with_tokens(&source, |tokens| {
                assert!(tokens.complete);
                assert!(tokens.bindings.contains("Debug"));
                let mut scope = Scope::default();
                scope.insert("cfg_rt".to_owned(), true);
                assert!(tokens.item(whole(&source), &mut scope, true).is_some());
                assert_eq!(scope.get("Debug"), Some(&false));
                assert!(scope.complete);
            });
        }
    }

    #[test]
    fn constant_items_preserve_function_boundaries_and_unnamed_constants() {
        let source = "cfg_rt! { pub const fn threshold() -> usize { 2048 } const _: usize = { 16384 }; pub mod runtime; }";
        with_tokens(source, |tokens| {
            let mut scope = Scope::default();
            scope.insert("cfg_rt".to_owned(), true);
            assert!(tokens.item(whole(source), &mut scope, true).is_some());
            assert!(scope.complete);
        });
    }

    #[test]
    fn constant_items_refuse_missing_semicolon_unknown_macros_and_work_overflow() {
        let malformed = [
            "const", "VALUE", ":", "usize", "=", "if", "true", "{", "1", "}", "else", "{", "2", "}",
        ];
        assert!(super::items(&malformed, 20, |_| Some(())).is_none());
        let source =
            "cfg_rt! { const VALUE: usize = if true { unknown!{} } else { 2 }; pub mod runtime; }";
        with_tokens(source, |tokens| {
            let mut scope = Scope::default();
            scope.insert("cfg_rt".to_owned(), true);
            assert!(tokens.item(whole(source), &mut scope, true).is_none());
            tokens.work.set(usize::MAX);
            assert!(tokens.item(whole(source), &mut scope, true).is_none());
        });
    }
    #[test]
    fn original_macro_delimiters_keep_constructor_ranges_and_unknown_effects() {
        for source in ["crate_root!();", "crate_root![];", "crate_root!{}"] {
            with_tokens(source, |tokens| {
                assert!(tokens.complete, "{source}");
                assert!(tokens.bindings.is_empty(), "{source}");
                let range = ByteRange {
                    start: 0,
                    end: u64::try_from(source.trim_end_matches(';').len())
                        .expect("bounded original invocation"),
                };
                assert_eq!(
                    tokens.range(range).expect("original invocation").first(),
                    Some(&"crate_root")
                );
                assert!(
                    tokens.effects(range, &mut Scope::default(), true).is_none(),
                    "{source}"
                );
                assert!(
                    tokens.item(range, &mut Scope::default(), true).is_none(),
                    "{source}"
                );
            });
        }
    }

    #[test]
    fn original_macro_delimiters_keep_literal_import_names_and_refuse_shadowed_derive() {
        for source in [
            "cfg_rt!(use other::Debug;);",
            "cfg_rt![use other::Debug;];",
            "cfg_rt!{use other::Debug;}",
        ] {
            with_tokens(source, |tokens| {
                assert!(tokens.complete, "{source}");
                assert!(tokens.bindings.contains("Debug"), "{source}");
                assert!(
                    !tokens.attribute(
                        &["derive", "(", "Debug", ")"],
                        &Scope::default(),
                        true,
                        20,
                        true,
                    ),
                    "{source}"
                );
            });
        }
    }

    #[test]
    fn cfg_expression_keeps_configuration_without_observed_values_unknown() {
        assert!(matches!(
            super::super::cfg(&["debug_assertions"], true, 20),
            Some(super::super::Condition::Unknown),
        ));
        assert!(matches!(
            super::super::cfg(&["feature", "=", "\"rt\""], true, 20),
            Some(super::super::Condition::Unknown),
        ));
    }

    #[test]
    fn original_module_callbacks_require_captured_range_and_work_budget() {
        let source = "cfg_rt! { mod runtime; unknown! { mod runtime; } }";
        let start = u64::try_from(source.find("mod runtime;").expect("original direct module"))
            .expect("module range");
        let nested = u64::try_from(
            source
                .rfind("mod runtime;")
                .expect("original nested module"),
        )
        .expect("module range");
        let direct = ByteRange {
            start,
            end: start + 12,
        };
        for (range, expected) in [
            (direct, vec![direct]),
            (
                ByteRange {
                    start: nested,
                    end: nested + 12,
                },
                Vec::new(),
            ),
            (
                ByteRange {
                    start,
                    end: start + 11,
                },
                Vec::new(),
            ),
        ] {
            with_tokens(source, |tokens| {
                let mut scope = Scope::default();
                scope.insert("cfg_rt".to_owned(), true);
                let mut found = Vec::new();
                let result =
                    tokens.item_modules(whole(source), &mut scope, false, &[range], |range, _| {
                        found.push(range);
                        Some(())
                    });
                assert!(result.is_none());
                assert_eq!(found, expected);
                tokens.work.set(usize::MAX);
                found.clear();
                assert!(
                    tokens
                        .item_modules(whole(source), &mut scope, false, &[range], |range, _| {
                            found.push(range);
                            Some(())
                        })
                        .is_none()
                );
                assert!(found.is_empty());
            });
        }
    }
}
