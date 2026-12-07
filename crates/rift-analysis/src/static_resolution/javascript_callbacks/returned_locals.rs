//! Calls through an object returned by a checked local binding.

use rift_syntax::EcmaScriptWellKnownName;
use rift_syntax::{EcmaScriptLanguage, EcmaScriptNodeKind};
use std::collections::{BTreeMap, BTreeSet};

use rift_core::ReferenceRole;
use rift_protocol::read::EdgeKind;
use rift_provider::NormalizedTarget;
use rift_syntax::{
    ByteRange, StaticBinding, StaticBindingKind, StaticCall, StaticCallee, SyntaxElement,
    SyntaxSource, registry,
};

use super::super::javascript::js_binding;
use super::{File, Index, StaticOccurrence, StaticResolution, Target, Work};

#[derive(Clone, Copy)]
struct ReturnedObject<'index, 'source> {
    file: &'index File<'source>,
    range: ByteRange,
}

type SourceTrees<'source> = BTreeMap<&'source str, Option<SourceTree>>;

struct SourceTree {
    nodes: Vec<SyntaxElement>,
    children: Vec<Vec<usize>>,
    locations: BTreeMap<(ByteRange, &'static str), usize>,
    unchecked_bindings: BTreeSet<ByteRange>,
}

impl SourceTree {
    fn capture(file: &File<'_>, work: &mut Work) -> Option<Self> {
        if !file.document.facts.declaration_syntax_complete() || !work.charge() {
            return None;
        }
        let document = registry::provider_for_extension("js")?
            .analyze(
                SyntaxSource {
                    path: file.document.path,
                    text: file.document.source,
                },
                file.document.facts.syntax_limits()?,
            )
            .ok()?;
        if document.has_errors() {
            return None;
        }
        let nodes = document.syntax_elements().to_vec();
        let mut children = vec![Vec::new(); nodes.len()];
        let mut locations = BTreeMap::new();
        let mut unchecked_bindings = BTreeSet::new();
        for (index, node) in nodes.iter().enumerate() {
            if !work.charge() {
                return None;
            }
            locations.insert((node.range, node.kind), index);
            if node.kind == EcmaScriptNodeKind::WithStatement.as_str()
                || (binding_token(node.kind)
                    && file.text(node.range).is_some_and(|name| {
                        name.contains('\\') || name == EcmaScriptWellKnownName::Eval.as_str()
                    }))
            {
                unchecked_bindings.insert(node.range);
            }
            if node.kind != EcmaScriptNodeKind::Comment.as_str()
                && let Some(parent) = node.parent
            {
                children.get_mut(parent)?.push(index);
            }
        }
        Some(Self {
            nodes,
            children,
            locations,
            unchecked_bindings,
        })
    }

    fn locate(&self, range: ByteRange, kind: &'static str) -> Option<usize> {
        self.locations.get(&(range, kind)).copied()
    }

    fn children(&self, node: usize) -> impl Iterator<Item = (usize, &SyntaxElement)> {
        self.children[node]
            .iter()
            .map(|&index| (index, &self.nodes[index]))
    }

    fn within(&self, range: ByteRange) -> impl Iterator<Item = &SyntaxElement> {
        let first = self
            .nodes
            .partition_point(|node| node.range.start < range.start);
        self.nodes[first..]
            .iter()
            .take_while(move |node| node.range.start < range.end)
            .filter(move |node| range.encloses(node.range))
    }

    fn local_statement_block(&self, local: Target<'_>) -> Option<usize> {
        let declaration = self.locate(
            local.symbol.item_range,
            EcmaScriptNodeKind::VariableDeclarator.as_str(),
        )?;
        let statement = self.nodes[declaration].parent?;
        let block = self.nodes[statement].parent?;
        (matches!(
            EcmaScriptNodeKind::parse(self.nodes[statement].kind),
            Some(EcmaScriptNodeKind::VariableDeclaration | EcmaScriptNodeKind::LexicalDeclaration)
        ) && matches!(
            EcmaScriptNodeKind::parse(self.nodes[block].kind),
            Some(EcmaScriptNodeKind::Program | EcmaScriptNodeKind::StatementBlock)
        ))
        .then_some(block)
    }

    fn final_return(&self, function: Target<'_>) -> Option<(usize, ByteRange, ByteRange)> {
        let body = self.locate(
            function.symbol.body_range?,
            EcmaScriptNodeKind::StatementBlock.as_str(),
        )?;
        let (statement, written) = self.children(body).last()?;
        let [value] = self.children[statement].as_slice() else {
            return None;
        };
        let value = &self.nodes[*value];
        (written.kind == EcmaScriptNodeKind::ReturnStatement.as_str()
            && value.kind == EcmaScriptNodeKind::Identifier.as_str())
        .then_some((body, written.range, value.range))
    }

    /// Requires fixed data properties or ordinary methods, with no competing key.
    fn closed_object(&self, file: &File<'_>, range: ByteRange, work: &mut Work) -> bool {
        let Some(object) = self.locate(range, EcmaScriptNodeKind::Object.as_str()) else {
            return false;
        };
        let mut names = BTreeSet::new();
        self.children(object).all(|(index, member)| {
            if !work.charge() {
                return false;
            }
            let key = match EcmaScriptNodeKind::parse(member.kind) {
                Some(EcmaScriptNodeKind::ShorthandPropertyIdentifier) => member,
                Some(EcmaScriptNodeKind::Pair | EcmaScriptNodeKind::MethodDefinition) => {
                    let Some((_, key)) = self.children(index).next() else {
                        return false;
                    };
                    if key.kind != EcmaScriptNodeKind::PropertyIdentifier.as_str()
                        || (member.kind == EcmaScriptNodeKind::MethodDefinition.as_str()
                            && member.range.start != key.range.start)
                    {
                        return false;
                    }
                    key
                }
                _ => return false,
            };
            file.text(key.range).is_some_and(|name| {
                name != EcmaScriptWellKnownName::Proto.as_str()
                    && !name.contains('\\')
                    && names.insert(name)
            })
        })
    }

    fn checks_binding_scope(&self, scope: ByteRange, work: &mut Work) -> bool {
        let start = ByteRange {
            start: scope.start,
            end: scope.start,
        };
        self.unchecked_bindings
            .range(start..)
            .take_while(|range| range.start < scope.end)
            .all(|range| work.charge() && !scope.encloses(*range))
    }

    fn receiver_sites(
        &self,
        file: &File<'_>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<Vec<ByteRange>> {
        if !self.checks_binding_scope(binding.scope, work) {
            return None;
        }
        let name = file.text(binding.name)?;
        let mut sites = Vec::new();
        for node in self.within(binding.scope) {
            if !work.charge() {
                return None;
            }
            if binding_token(node.kind)
                && node.range != binding.name
                && file.text(node.range) == Some(name)
            {
                sites.push(node.range);
            }
        }
        Some(sites)
    }

    fn receiver_free_function(&self, file: &File<'_>, target: Target<'_>, work: &mut Work) -> bool {
        plain_function(file, target)
            && target.symbol.body_range.is_some()
            && self.within(target.symbol.item_range).all(|node| {
                work.charge()
                    && !matches!(
                        EcmaScriptNodeKind::parse(node.kind),
                        Some(
                            EcmaScriptNodeKind::This
                                | EcmaScriptNodeKind::Super
                                | EcmaScriptNodeKind::CallExpression
                                | EcmaScriptNodeKind::NewExpression
                        )
                    )
                    && (node.kind != EcmaScriptNodeKind::Identifier.as_str()
                        || file.text(node.range).is_some_and(|name| {
                            !EcmaScriptWellKnownName::Arguments.matches(name)
                                && !name.contains('\\')
                        }))
            })
    }
}

fn binding_token(kind: &str) -> bool {
    matches!(
        EcmaScriptNodeKind::parse(kind),
        Some(
            EcmaScriptNodeKind::Identifier
                | EcmaScriptNodeKind::ShorthandPropertyIdentifier
                | EcmaScriptNodeKind::ShorthandPropertyIdentifierPattern
        )
    )
}

fn tree<'cache, 'source>(
    cache: &'cache mut SourceTrees<'source>,
    file: &File<'source>,
    work: &mut Work,
) -> Option<&'cache SourceTree> {
    cache
        .entry(file.document.path.as_str())
        .or_insert_with(|| SourceTree::capture(file, work))
        .as_ref()
}

fn plain_function(file: &File<'_>, target: Target<'_>) -> bool {
    target.symbol.syntax_element_kind == Some(EcmaScriptNodeKind::FunctionDeclaration.as_str())
        && target.symbol.name_range.is_some_and(|name| {
            file.text(ByteRange {
                start: target.symbol.item_range.start,
                end: name.start,
            })
            .is_some_and(|header| EcmaScriptNodeKind::Function.matches(header.trim_ascii()))
        })
}

impl<'source> Index<'source> {
    /// Recovers only Calls that the earlier resolution passes left without a target.
    pub(in crate::static_resolution) fn resolve_javascript_returned_local_calls(
        &self,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let start = result.occurrences.len();
        let mut syntax = BTreeMap::new();
        for file in self.files.values() {
            if work.exhausted {
                break;
            }
            if file.document.facts.language().name != EcmaScriptLanguage::JavaScript.as_str() {
                continue;
            }
            let Some(coverage) = result.edge_calls.get_mut(file.document.placement.unit()) else {
                continue;
            };
            if coverage.unavailable {
                continue;
            }
            let mut recovered = BTreeSet::new();
            for range in &coverage.unresolved {
                if !work.charge() {
                    break;
                }
                if recovered.contains(range) {
                    continue;
                }
                if let Some(call) = file.callbacks.calls.get(range)
                    && let Some(found) = self.returned_local_call(file, call, &mut syntax, work)
                {
                    result.occurrences.push(found);
                    recovered.insert(*range);
                }
            }
            coverage
                .unresolved
                .retain(|range| !recovered.contains(range));
            coverage.recover(EdgeKind::Calls, recovered.len());
        }
        let resolved = result.occurrences.len() - start;
        result.javascript_returned_local_call_start = (resolved > 0).then_some(start);
        result.unresolved_sites = result.unresolved_sites.saturating_sub(resolved);
        if let Some(count) = result.omitted.get_mut(&EdgeKind::Calls) {
            *count = count.saturating_sub(u64::try_from(resolved).unwrap_or(u64::MAX));
            if *count == 0 {
                result.omitted.remove(&EdgeKind::Calls);
            }
        }
    }

    fn returned_local_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        syntax: &mut SourceTrees<'source>,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let StaticCallee::Member { receiver, member } = call.callee else {
            return None;
        };
        let (binding, declared) = self.returned_local_binding(file, receiver, work)?;
        let initializer = declared.symbol.body_range?;
        let initial_call = file.callbacks.calls.get(&initializer).copied()?;
        if initial_call.callee != StaticCallee::Direct
            || !only_intervening_calls(
                file,
                declared.symbol.item_range.end,
                call.range.start,
                &BTreeSet::new(),
                work,
            )
        {
            return None;
        }
        let scopes = self.javascript.scopes.get(file.document.path.as_str())?;
        if scopes
            .deferred
            .resolve(binding.name.start, binding.name.end)
            != scopes.deferred.resolve(receiver.start, receiver.end)
        {
            return None;
        }
        let object = self.checked_returned_object(file, initial_call, syntax, work)?;
        let tree = tree(syntax, file, work)?;
        tree.locate(receiver, EcmaScriptNodeKind::Identifier.as_str())?;
        let block = tree.local_statement_block(declared)?;
        if !tree.nodes[block].range.encloses(call.range) {
            return None;
        }
        if tree.receiver_sites(file, binding, work)?.as_slice() != [receiver] {
            return None;
        }
        let member =
            Self::javascript_literal_member(object.file, object.range, file.text(member)?, work)?;
        let target = self.checked_returned_member(object.file, member, syntax, work)?;
        let mut occurrence = self.occurrence(
            file,
            call.range,
            call.callee_range,
            ReferenceRole::Call,
            target,
        )?;
        if !matches!(occurrence.target, NormalizedTarget::Symbol(_)) {
            return None;
        }
        occurrence.edge_from = Some(self.javascript_call_from(file, call.range, work)?);
        Some(occurrence)
    }

    fn checked_returned_member(
        &self,
        file: &File<'source>,
        member: Target<'source>,
        syntax: &mut SourceTrees<'source>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if let Some(target) = member.callable() {
            return Some(target);
        }
        if let Some(target) = self.javascript_local_pair_callable(file, member, work) {
            return self
                .checked_function_binding(file, target, syntax, work)
                .then_some(target);
        }
        if member.symbol.syntax_element_kind
            != Some(EcmaScriptNodeKind::ShorthandPropertyIdentifier.as_str())
        {
            return None;
        }
        self.checked_lexical_binding(file, member.symbol.name_range?, syntax, work)?;
        let target = self.javascript_shorthand_target(member, work)?;
        let origin = self.files.get(target.file.path.as_str())?;
        self.checked_function_binding(origin, target, syntax, work)
            .then_some(member)
    }

    fn checked_lexical_binding(
        &self,
        file: &File<'source>,
        site: ByteRange,
        syntax: &mut SourceTrees<'source>,
        work: &mut Work,
    ) -> Option<&'source StaticBinding> {
        let binding = js_binding(
            file,
            &self.javascript,
            file.text(site)?,
            site.start,
            ReferenceRole::Read,
            work,
        )?;
        (!file.javascript_binding_reassigned(binding)
            && tree(syntax, file, work)?.checks_binding_scope(binding.scope, work))
        .then_some(binding)
    }

    fn checked_function_binding(
        &self,
        file: &File<'source>,
        target: Target<'source>,
        syntax: &mut SourceTrees<'source>,
        work: &mut Work,
    ) -> bool {
        target.symbol.name_range.is_some_and(|name| {
            self.checked_lexical_binding(file, name, syntax, work)
                .is_some_and(|binding| binding.name == name)
        })
    }

    fn returned_local_binding(
        &self,
        file: &File<'source>,
        site: ByteRange,
        work: &mut Work,
    ) -> Option<(&'source StaticBinding, Target<'source>)> {
        let binding = js_binding(
            file,
            &self.javascript,
            file.text(site)?,
            site.start,
            ReferenceRole::Read,
            work,
        )?;
        if binding.kind != StaticBindingKind::Local || file.javascript_binding_reassigned(binding) {
            return None;
        }
        let local = file.target_at(binding.name)?;
        (local.symbol.syntax_element_kind == Some(EcmaScriptNodeKind::VariableDeclarator.as_str())
            && local.symbol.item_range.end <= site.start)
            .then_some((binding, local))
    }

    fn checked_returned_object<'index>(
        &'index self,
        file: &File<'source>,
        call: &StaticCall,
        syntax: &mut SourceTrees<'source>,
        work: &mut Work,
    ) -> Option<ReturnedObject<'index, 'source>> {
        work.javascript_lookup(|work| {
            let (function, declared, objects) =
                self.javascript_call_returned_objects(file, call, work)?;
            if declared.document.facts.language().name != EcmaScriptLanguage::JavaScript.as_str()
                || !plain_function(declared, function)
            {
                return None;
            }
            let [None] = objects else {
                return None;
            };
            self.checked_lexical_binding(file, call.callee_range, syntax, work)?;
            if !self.checked_function_binding(declared, function, syntax, work) {
                return None;
            }
            self.checked_named_return(declared, function, syntax, work)
        })
    }

    fn checked_named_return<'index>(
        &'index self,
        file: &'index File<'source>,
        function: Target<'source>,
        syntax: &mut SourceTrees<'source>,
        work: &mut Work,
    ) -> Option<ReturnedObject<'index, 'source>> {
        let parsed = tree(syntax, file, work)?;
        let (body, statement, name) = parsed.final_return(function)?;
        let (binding, local) = self.returned_local_binding(file, name, work)?;
        if parsed.local_statement_block(local)? != body {
            return None;
        }
        let initializer = local.symbol.body_range?;
        let sites = parsed.receiver_sites(file, binding, work)?;
        let declaration_end = local.symbol.item_range.end;
        let mut allowed_calls = BTreeSet::new();
        if parsed.closed_object(file, initializer, work) {
            return (sites.as_slice() == [name]
                && only_intervening_calls(
                    file,
                    declaration_end,
                    statement.start,
                    &allowed_calls,
                    work,
                ))
            .then_some(ReturnedObject {
                file,
                range: initializer,
            });
        }
        let call = file.callbacks.calls.get(&initializer).copied()?;
        if call.callee != StaticCallee::Direct {
            return None;
        }
        let mut methods = Vec::new();
        for site in sites.into_iter().filter(|site| *site != name) {
            if site.start < declaration_end || site.end > statement.start {
                return None;
            }
            let call = forwarded_method(file, parsed, body, site, work)?;
            let StaticCallee::Member { member, .. } = call.callee else {
                return None;
            };
            methods.push(file.text(member)?);
            allowed_calls.insert(call.range);
        }
        if !only_intervening_calls(file, declaration_end, statement.start, &allowed_calls, work) {
            return None;
        }
        let object = self.checked_returned_object(file, call, syntax, work)?;
        for method in methods {
            let pair = Self::javascript_literal_member(object.file, object.range, method, work)?;
            let implementation = self.javascript_local_pair_callable(object.file, pair, work)?;
            if !self.checked_function_binding(object.file, implementation, syntax, work)
                || !tree(syntax, object.file, work)?.receiver_free_function(
                    object.file,
                    implementation,
                    work,
                )
            {
                return None;
            }
        }
        Some(object)
    }
}

fn only_intervening_calls(
    file: &File<'_>,
    start: u64,
    end: u64,
    allowed: &BTreeSet<ByteRange>,
    work: &mut Work,
) -> bool {
    file.callbacks
        .calls
        .range(ByteRange { start, end: start }..)
        .take_while(|(range, _)| range.start < end)
        .all(|(range, _)| work.charge() && allowed.contains(range))
}

fn forwarded_method<'source>(
    file: &File<'source>,
    parsed: &SourceTree,
    block: usize,
    receiver: ByteRange,
    work: &mut Work,
) -> Option<&'source StaticCall> {
    let name = parsed.locate(receiver, EcmaScriptNodeKind::Identifier.as_str())?;
    let member = parsed.nodes[name].parent?;
    let call = parsed.nodes[member].parent?;
    let statement = parsed.nodes[call].parent?;
    if !work.charge()
        || parsed.nodes[statement].kind != EcmaScriptNodeKind::ExpressionStatement.as_str()
        || parsed.nodes[statement].parent != Some(block)
    {
        return None;
    }
    let call = file
        .callbacks
        .calls
        .get(&parsed.nodes[call].range)
        .copied()?;
    matches!(call.callee, StaticCallee::Member { receiver: written, .. }
        if receiver == written && call.callee_range == parsed.nodes[member].range)
    .then_some(call)
}
