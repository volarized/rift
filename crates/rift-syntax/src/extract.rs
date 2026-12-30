//! The bounded tree walk every provider's `analyze` shares.
//!
//! The walk is grammar-agnostic. Per-language decisions - what counts as a
//! declaration, which syntax element opens a nesting scope, where an attached span
//! starts - come from the grammar's [`GrammarRules`], so a new language
//! plugs in without touching the walk or its syntax element and depth budgets.

mod kept;
mod moved;

pub(crate) use kept::{
    Change, EditedWalk, KeptWalk, MemberContext, WalkContext, Walks, extract_held, unwritten,
};
pub(crate) use moved::{Join, Moved, Place, row_lists, unmoved};

use std::rc::Rc;
use std::sync::Arc;

use rift_error::errors;
use rift_protocol::read::{Documentation, Extensions, Language, Signature, SymbolKind};
use tree_sitter::{Node, TreeCursor};

use crate::SyntaxNames;
use crate::document::{ByteRange, SyntaxElement, SyntaxSymbol};
use crate::failure::{RiftError, position_overflow};
use crate::provider::{SOURCE_BYTES_MAX_DEFAULT, SyntaxLimits, SyntaxSource};

/// Pushes one worklist entry per named child of `syntax element`, reversed, so a
/// worklist that pops from its end visits the children in source order.
///
/// `cursor` steps from each child to its next sibling, so the work is linear
/// in the child count. [`Node::child`] and [`Node::named_child`] start again
/// from the first child on every call, so indexing each child in turn is
/// quadratic in that count, and a file of comment lines alone places every
/// line under the root.
pub(crate) fn push_named_children<'tree, T>(
    pending: &mut Vec<T>,
    cursor: &mut TreeCursor<'tree>,
    syntax_element: Node<'tree>,
    entry: impl FnMut(Node<'tree>) -> T,
) {
    let first_child = pending.len();
    pending.extend(syntax_element.named_children(cursor).map(entry));
    pending[first_child..].reverse();
}

/// Bytes of container names the rows of one file may repeat, for each byte of source the
/// limits accept.
const REPEATED_NAME_BYTES_PER_SOURCE_BYTE: usize = 32;

/// The container names one file's rows repeat.
///
/// Every scope, declaration and export binding under a container spells the container's
/// qualified name again, so a long name counts once for each time it is written.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RepeatedNames {
    bytes: usize,
    bytes_max: usize,
}

impl RepeatedNames {
    /// None repeated yet. Limits below the default source bound keep the default's allowance.
    pub(crate) fn within(limits: SyntaxLimits) -> Self {
        let source_bytes = limits.source_bytes_max().max(SOURCE_BYTES_MAX_DEFAULT);
        Self {
            bytes: 0,
            bytes_max: source_bytes.saturating_mul(REPEATED_NAME_BYTES_PER_SOURCE_BYTE),
        }
    }

    /// Counts `copies` of a name of `name_bytes`, before they are made.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the file repeats more than its limits accept.
    pub(crate) fn count(&mut self, name_bytes: usize, copies: usize) -> Result<(), RiftError> {
        self.bytes = self.bytes.saturating_add(name_bytes.saturating_mul(copies));
        if self.bytes > self.bytes_max {
            return errors::syntax::facts_text_exceeded().fail();
        }
        Ok(())
    }
}

/// The syntax elements the walk has visited, each with its parent and previous named
/// sibling.
///
/// Tree-sitter's `Node::parent`, `Node::prev_sibling`, and `Node::next_sibling`
/// search again from the root or from the parent's first child on every call,
/// so a rule stepping through a run of siblings with them is quadratic in the
/// run's length. The walk visits every named syntax element once, children in source
/// order, and records both as it goes, so each step is one lookup.
#[derive(Debug, Default)]
pub(crate) struct Visits<'tree> {
    /// Every visited syntax element, by visit index.
    syntax_elements: Vec<Node<'tree>>,
    /// Each visited syntax element's parent.
    parents: Vec<Option<usize>>,
    /// Each visited syntax element's previous sibling, when that sibling is named.
    previous_siblings: Vec<Option<usize>>,
    /// Each visited syntax element's most recently visited child.
    last_children: Vec<Option<usize>>,
    /// Bytes of container names the walk wrote for the visited syntax elements.
    repeated_name_bytes: usize,
}

impl<'tree> Visits<'tree> {
    /// The links of every named syntax element under `root`, as a walk of the whole tree
    /// records them.
    pub(crate) fn of(root: Node<'tree>) -> Self {
        let mut visits = Self::default();
        let mut pending = vec![Queued::root(root)];
        let mut cursor = root.walk();
        while let Some(queued) = pending.pop() {
            let element = queued.syntax_element;
            let index = visits.visit(element, queued.parent, queued.follows_named_sibling);
            queue_children(
                &mut pending,
                &mut cursor,
                element,
                index,
                &queued.qualification,
                0,
            );
        }
        visits
    }

    /// Records one visited syntax element and returns its visit index.
    ///
    /// A syntax element's parent is visited before it and its earlier siblings are
    /// visited before it, so the parent's most recently visited child is the
    /// previous named sibling whenever no anonymous token stands between.
    fn visit(
        &mut self,
        syntax_element: Node<'tree>,
        parent: Option<usize>,
        follows_named_sibling: bool,
    ) -> usize {
        let index = self.syntax_elements.len();
        let previous_child = parent.and_then(|parent| self.last_children[parent].replace(index));
        self.syntax_elements.push(syntax_element);
        self.parents.push(parent);
        self.previous_siblings
            .push(previous_child.filter(|_| follows_named_sibling));
        self.last_children.push(None);
        index
    }

    /// The innermost named syntax element containing a nonempty source range.
    /// Source order locates the last possible child; cached parents find its owner.
    pub(crate) fn containing(&self, range: ByteRange) -> Option<Visited<'_, 'tree>> {
        let start = usize::try_from(range.start).ok()?;
        let end = usize::try_from(range.end).ok()?;
        if start >= end {
            return None;
        }
        let mut index = self
            .syntax_elements
            .partition_point(|element| element.start_byte() <= start)
            .checked_sub(1)?;
        loop {
            let element = self.syntax_elements[index];
            if element.start_byte() <= start && end <= element.end_byte() {
                return Some(self.visited(index));
            }
            index = self.parents[index]?;
        }
    }

    /// The visited syntax elements of one grammar kind, in source order.
    pub(crate) fn of_kind(&self, kind: u16) -> impl Iterator<Item = Node<'tree>> {
        let elements = self.syntax_elements.iter().copied();
        elements.filter(move |element| element.kind_id() == kind)
    }

    /// The visited syntax element at `index`.
    fn visited(&self, index: usize) -> Visited<'_, 'tree> {
        Visited {
            visits: self,
            index,
        }
    }
}

/// One visited syntax element, with the parent and previous named sibling the walk
/// recorded for it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Visited<'walk, 'tree> {
    visits: &'walk Visits<'tree>,
    index: usize,
}

impl<'tree> Visited<'_, 'tree> {
    /// The visited syntax element.
    pub(crate) fn syntax_element(self) -> Node<'tree> {
        self.visits.syntax_elements[self.index]
    }

    /// The syntax element's parent; `None` for the root.
    pub(crate) fn parent(self) -> Option<Self> {
        self.visits.parents[self.index].map(|index| self.visits.visited(index))
    }

    /// The sibling immediately before the syntax element, when that sibling is named;
    /// `None` when the syntax element comes first or an anonymous token precedes it.
    pub(crate) fn previous_sibling(self) -> Option<Self> {
        self.visits.previous_siblings[self.index].map(|index| self.visits.visited(index))
    }
}

/// Per-grammar decisions the shared walk delegates.
pub(crate) trait GrammarRules {
    /// Export binding recorded at this visited syntax element, when the grammar supplies one.
    fn export_binding(
        &self,
        _visited: Visited<'_, '_>,
        _text: &str,
        _qualification: &str,
    ) -> Result<Option<crate::SyntaxExportBinding>, RiftError> {
        Ok(None)
    }
    /// The declaration facts behind the visited syntax element; `None` for a syntax element that
    /// declares nothing.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when a grammar position cannot fit the wire
    /// width.
    fn declaration(
        &self,
        visited: Visited<'_, '_>,
        text: &str,
    ) -> Result<Option<Declaration>, RiftError>;

    /// The qualification the visited declaration takes when it differs from
    /// the one its enclosing scopes hand down; `None` keeps `qualification`.
    fn declaration_qualification(
        &self,
        _visited: Visited<'_, '_>,
        _text: &str,
        _qualification: &str,
    ) -> Option<String> {
        None
    }

    /// The name child declarations nest under; `None` when `syntax_element` opens no
    /// scope.
    fn container_name(&self, syntax_element: Node<'_>, text: &str) -> Option<String>;

    /// The qualification declarations under this syntax element take when it differs from
    /// the one its enclosing scopes hand down; `None` keeps `parent`.
    fn child_qualification(
        &self,
        syntax_element: Node<'_>,
        text: &str,
        parent: &str,
    ) -> Option<String> {
        self.container_name(syntax_element, text)
            .map(|name| qualify(self.qualification_separator(), parent, &name))
    }

    /// Byte offset where the visited syntax element's whole declaration starts,
    /// attached attributes and doc comments included.
    fn declaration_start(&self, visited: Visited<'_, '_>, text: &str) -> usize;

    /// The whole declaration that contains the visited declaration name.
    fn declaration_syntax_element<'tree>(&self, visited: Visited<'_, 'tree>) -> Node<'tree> {
        visited.syntax_element()
    }

    /// Byte offset where the authored text of the visited item starts, without what is
    /// attached to it.
    fn signature_start(&self, visited: Visited<'_, '_>, _text: &str) -> usize {
        self.declaration_syntax_element(visited).start_byte()
    }

    /// Whether the declaration renders a callable signature.
    fn renders_signature(&self, _visited: Visited<'_, '_>) -> bool {
        true
    }

    /// The grammar's exact declaration name field, absent for providers without one.
    fn name_range(&self, _syntax_element: Node<'_>) -> Result<Option<ByteRange>, RiftError> {
        Ok(None)
    }

    /// Captured Rust module path state; unsupported grammars leave it unknown.
    fn module_path(
        &self,
        _visited: Visited<'_, '_>,
        _text: &str,
    ) -> Result<Option<crate::RustModulePath>, RiftError> {
        Ok(None)
    }

    /// Whether the visited Rust impl has a structural self type.
    fn rust_structural_impl(&self, _syntax_element: Node<'_>) -> bool {
        false
    }

    /// Whether the visited ECMAScript declaration stands in an ambient file, module or namespace
    /// body that exports each declaration implicitly: one with no export list or assignment.
    fn ecmascript_implicit_export(&self, _visited: Visited<'_, '_>) -> bool {
        false
    }

    /// Captured Python import and overload decorator association.
    fn python_overload(
        &self,
        _visited: Visited<'_, '_>,
        _text: &str,
    ) -> Result<Option<crate::PythonOverload>, RiftError> {
        Ok(None)
    }

    /// The separator qualified names join with, such as `::`.
    fn qualification_separator(&self) -> &'static str;

    /// What the rows of a top-level statement depend on outside it, for a walk that is kept;
    /// `None` when every walk covers the whole file.
    fn walk_context(&self) -> Option<WalkContext> {
        None
    }

    /// Whether no row of the statement after `statement` depends on `statement`, and none of
    /// its own on what follows, except through [`Self::walk_context`].
    fn closes_block(&self, _statement: Node<'_>) -> bool {
        false
    }

    /// What the rows of the members that `body` holds for `owner` depend on outside each of
    /// them, besides the text of the statement before the body and what [`Self::closes_block`]
    /// and [`Self::walk_context`] say of statements. `None` when they are walked together.
    fn member_context(
        &self,
        _owner: Node<'_>,
        _body: Node<'_>,
        _text: &str,
    ) -> Option<MemberContext> {
        None
    }
}

/// One declaration's rendered facts, before the walk adds qualification and
/// spans.
#[derive(Debug)]
pub(crate) struct Declaration {
    /// Declared short name.
    pub(crate) name: String,
    /// The provider's kind word, carried on the wire unchanged.
    pub(crate) kind: &'static str,
    /// Portable categories, in the grammar's declared order.
    pub(crate) kinds: Vec<SymbolKind>,
    /// Authored visibility spelling; `None` when the language states none.
    pub(crate) visibility: Option<String>,
    /// The implementation part's span; `None` for a declaration without one.
    pub(crate) body_range: Option<ByteRange>,
    /// Doc comments the grammar attaches to this declaration; empty when
    /// nothing attaches. Carried through to [`SyntaxSymbol::documentation`]
    /// unchanged - the walk itself never inspects a comment's syntax.
    pub(crate) documentation: Vec<Documentation>,
    /// Exact source ranges for attached documentation.
    pub(crate) documentation_ranges: Vec<ByteRange>,
}

/// Converts one syntax element's span to the wire byte width.
pub(crate) fn byte_range(syntax_element: Node<'_>) -> Result<ByteRange, RiftError> {
    let start = u64::try_from(syntax_element.start_byte())
        .map_err(|source| position_overflow(syntax_element, source))?;
    let end = u64::try_from(syntax_element.end_byte())
        .map_err(|source| position_overflow(syntax_element, source))?;
    Ok(ByteRange { start, end })
}

/// Walks the parsed tree once, collecting named syntax elements and declarations
/// within the configured syntax element and depth budgets.
///
/// # Errors
///
/// Returns [`RiftError`] when the tree exceeds a bound or a position
/// cannot fit the wire width.
pub(crate) fn extract(
    root: Node<'_>,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    language: &Language,
    rules: &dyn GrammarRules,
) -> Result<(Vec<SyntaxElement>, Vec<SyntaxSymbol>), RiftError> {
    let (syntax_elements, symbols, _) =
        extract_with_export_bindings(root, source, limits, language, rules)?;
    Ok((syntax_elements, symbols))
}

pub(crate) type Extraction = (
    Vec<SyntaxElement>,
    Vec<SyntaxSymbol>,
    Vec<crate::SyntaxExportBinding>,
);

/// Records export bindings in the same bounded tree walk as syntax elements and declarations.
pub(crate) fn extract_with_export_bindings(
    root: Node<'_>,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    language: &Language,
    rules: &dyn GrammarRules,
) -> Result<Extraction, RiftError> {
    extract_with_capture(root, source, limits, language, rules, None)
}

pub(crate) fn extract_with_capture(
    root: Node<'_>,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    language: &Language,
    rules: &dyn GrammarRules,
    capture: Option<&mut crate::static_analysis::Capture<'_>>,
) -> Result<Extraction, RiftError> {
    extract_with_visits(root, source, limits, language, rules, capture)
        .map(|(extraction, _)| extraction)
}

/// Retains the bounded walk's links for a later grammar-specific collection pass.
pub(crate) fn extract_with_visits<'tree>(
    root: Node<'tree>,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    language: &Language,
    rules: &dyn GrammarRules,
    capture: Option<&mut crate::static_analysis::Capture<'_>>,
) -> Result<(Extraction, Visits<'tree>), RiftError> {
    let walk = Walk {
        root,
        source,
        limits,
        language,
        rules,
    };
    walk.run(capture, None)
}

/// What one walk reads.
#[derive(Clone, Copy)]
pub(crate) struct Walk<'walk, 'tree> {
    pub(crate) root: Node<'tree>,
    pub(crate) source: SyntaxSource<'walk>,
    pub(crate) limits: SyntaxLimits,
    pub(crate) language: &'walk Language,
    pub(crate) rules: &'walk dyn GrammarRules,
}

impl<'tree> Walk<'_, 'tree> {
    /// Walks the tree, or the root and the top-level statements `marks` selects.
    fn run(
        self,
        mut capture: Option<&mut crate::static_analysis::Capture<'_>>,
        mut marks: Option<&mut kept::Marks<'tree>>,
    ) -> Result<(Extraction, Visits<'tree>), RiftError> {
        let (text, rules) = (self.source.text, self.rules);
        let names =
            SyntaxNames::new(self.language).expect("a syntax provider uses a shipped grammar");
        let grammar = names.grammar();
        assert_eq!(
            &*self.root.language(),
            grammar,
            "a syntax provider must parse with its shipped grammar",
        );
        let mut rows: Extraction = (Vec::new(), Vec::new(), Vec::new());
        let mut visits = Visits::default();
        let mut repeated = RepeatedNames::within(self.limits);
        let mut pending = vec![Queued::root(self.root)];
        let mut cursor = self.root.walk();
        while let Some(queued) = pending.pop() {
            let Queued {
                syntax_element,
                parent,
                qualification,
                depth,
                follows_named_sibling,
            } = queued;
            self.admit_depth(depth)?;
            assert!(
                rows.0.len() < self.limits.syntax_elements_max(),
                "the enqueue guard must keep the walker below the syntax_element bound: \
                 syntax_elements={}, syntax_elements_max={}",
                rows.0.len(),
                self.limits.syntax_elements_max(),
            );
            if let Some(marks) = marks.as_deref_mut() {
                let lengths = || lengths(&rows, capture.as_deref());
                marks.enter(syntax_element, parent, rules, lengths);
            }

            let syntax_element_index = visits.visit(syntax_element, parent, follows_named_sibling);
            rows.0.push(SyntaxElement {
                kind: grammar
                    .node_kind_for_id(syntax_element.kind_id())
                    .expect("a parsed syntax element kind belongs to its shipped grammar"),
                range: byte_range(syntax_element)?,
                parent,
                has_error: syntax_element.is_error() || syntax_element.is_missing(),
            });

            let visited = visits.visited(syntax_element_index);
            if let Some(capture) = capture.as_deref_mut() {
                capture.record(visited)?;
            }
            if let Some(binding) = rules.export_binding(visited, text, &qualification)? {
                repeated.count(qualification.len(), 1)?;
                rows.2.push(binding);
            }
            if let Some(declaration) = rules.declaration(visited, text)? {
                let own = rules.declaration_qualification(visited, text, &qualification);
                let own = own.as_deref().unwrap_or(&qualification);
                repeated.count(own.len(), 2)?;
                rows.1.push(qualified_symbol(
                    declaration,
                    visited,
                    text,
                    own,
                    self.language,
                    rules,
                    grammar,
                )?);
            }
            let child_qualification =
                match rules.child_qualification(syntax_element, text, &qualification) {
                    Some(name) => {
                        repeated.count(name.len(), 1)?;
                        Rc::from(name)
                    }
                    None => qualification,
                };

            self.admit_count(pending.len() + rows.0.len() + syntax_element.named_child_count())?;
            queue_children(
                &mut pending,
                &mut cursor,
                syntax_element,
                syntax_element_index,
                &child_qualification,
                depth + 1,
            );
            if let Some(marks) = marks.as_deref_mut() {
                let lengths = || lengths(&rows, capture.as_deref());
                marks.queued(syntax_element, syntax_element_index, &mut pending, lengths);
            }
        }
        if let Some(marks) = marks {
            marks.finish(|| lengths(&rows, capture.as_deref()));
        }
        visits.repeated_name_bytes = repeated.bytes;
        Ok((rows, visits))
    }

    fn admit_depth(self, depth: usize) -> Result<(), RiftError> {
        if depth > self.limits.syntax_depth_max() {
            return errors::syntax::too_deep()
                .path(self.source.path)
                .syntax_depth_max(self.limits.syntax_depth_max())
                .fail();
        }
        Ok(())
    }

    fn admit_count(self, syntax_elements: usize) -> Result<(), RiftError> {
        if syntax_elements > self.limits.syntax_elements_max() {
            return errors::syntax::too_many_syntax_elements()
                .path(self.source.path)
                .syntax_elements_max(self.limits.syntax_elements_max())
                .fail();
        }
        Ok(())
    }
}

/// Length of every row list, in the order a [`Join`] takes them.
fn lengths(
    (syntax_elements, symbols, export_bindings): &Extraction,
    capture: Option<&crate::static_analysis::Capture<'_>>,
) -> Vec<usize> {
    let mut lengths = vec![syntax_elements.len(), symbols.len(), export_bindings.len()];
    if let Some(capture) = capture {
        capture.lengths(&mut lengths);
    }
    lengths
}

/// One syntax element the walk has queued, with what its visit needs from its parent.
struct Queued<'tree> {
    syntax_element: Node<'tree>,
    /// The parent's visit index; `None` for the root.
    parent: Option<usize>,
    /// The qualification declarations under this syntax element take, shared by all of
    /// one scope.
    qualification: Rc<str>,
    depth: usize,
    /// Whether a named sibling immediately precedes this syntax element.
    follows_named_sibling: bool,
}

impl<'tree> Queued<'tree> {
    fn root(syntax_element: Node<'tree>) -> Self {
        Self {
            syntax_element,
            parent: None,
            qualification: Rc::from(""),
            depth: 0,
            follows_named_sibling: false,
        }
    }
}

/// Queues `syntax element`'s named children so they pop in source order, each marked
/// with whether a named sibling immediately precedes it. The anonymous
/// children are read only to set that mark.
fn queue_children<'tree>(
    pending: &mut Vec<Queued<'tree>>,
    cursor: &mut TreeCursor<'tree>,
    syntax_element: Node<'tree>,
    parent: usize,
    qualification: &Rc<str>,
    depth: usize,
) {
    let first_child = pending.len();
    let mut follows_named_sibling = false;
    for child in syntax_element.children(cursor) {
        if child.is_named() {
            pending.push(Queued {
                syntax_element: child,
                parent: Some(parent),
                qualification: Rc::clone(qualification),
                depth,
                follows_named_sibling,
            });
        }
        follows_named_sibling = child.is_named();
    }
    pending[first_child..].reverse();
}

/// Places one rendered declaration in the file's symbol space: qualification,
/// container, the attachment-extended span, and the signature its kinds and
/// body range derive.
fn qualified_symbol(
    declaration: Declaration,
    visited: Visited<'_, '_>,
    text: &str,
    qualification: &str,
    language: &Language,
    rules: &dyn GrammarRules,
    grammar: &'static tree_sitter::Language,
) -> Result<SyntaxSymbol, RiftError> {
    let visited_syntax_element = visited.syntax_element();
    let syntax_element = rules.declaration_syntax_element(visited);
    let item_range = byte_range(syntax_element)?;
    let start = rules.declaration_start(visited, text);
    let start = u64::try_from(start).map_err(|source| position_overflow(syntax_element, source))?;
    let written = u64::try_from(rules.signature_start(visited, text))
        .map_err(|source| position_overflow(syntax_element, source))?;
    let written = ByteRange {
        start: written,
        end: item_range.end,
    };
    let signatures: Vec<Signature> = rules
        .renders_signature(visited)
        .then(|| callable_signature(&declaration, written, text, language))
        .flatten()
        .into_iter()
        .collect();
    Ok(SyntaxSymbol {
        declaration_ordinal: 0,
        qualified_name: qualify(
            rules.qualification_separator(),
            qualification,
            &declaration.name,
        ),
        container: (!qualification.is_empty()).then(|| qualification.to_owned()),
        name: declaration.name,
        kind: declaration.kind,
        syntax_element_kind: grammar.node_kind_for_id(syntax_element.kind_id()),
        kinds: declaration.kinds,
        visibility: declaration.visibility,
        range: ByteRange {
            start,
            end: item_range.end,
        },
        item_range,
        name_range: rules.name_range(visited_syntax_element)?,
        body_range: declaration.body_range,
        signatures: Arc::from(signatures),
        documentation: Arc::from(declaration.documentation),
        documentation_ranges: declaration.documentation_ranges,
        module_path: rules.module_path(visited, text)?,
        python_overload: rules.python_overload(visited, text)?.map(Box::new),
        rust_structural_impl: rules.rust_structural_impl(syntax_element),
        ecmascript_implicit_export: rules.ecmascript_implicit_export(visited),
    })
}

/// The terminator a bodyless declaration ends its item text with in every
/// grammar that spells one: `fn next(&mut self) -> Option<Self::Item>;`,
/// `map<U>(callbackfn: (value: T) => U): U[];`.
const DECLARATION_TERMINATOR: char = ';';

/// A bodyless declaration's own item text as its signature, without its
/// closing `DECLARATION_TERMINATOR` and the whitespace around it.
fn bodyless_display(item: &str) -> &str {
    let item = item.trim_end();
    item.strip_suffix(DECLARATION_TERMINATOR)
        .unwrap_or(item)
        .trim_end()
}

/// One rendered callable form for a declaration the grammar marks
/// [`SymbolKind::Callable`]: the source text from the declaration's own item
/// start to where its implementation begins, trimmed of trailing whitespace.
/// A declaration with no implementation - a trait method with no body, an
/// interface method signature, a TypeScript overload - renders its whole item
/// text without the closing `;`. `None` for a declaration that is not
/// callable.
///
/// This is the one place `signatures` is derived: every provider's grammar
/// already states whether a kind is callable (`Declaration::kinds`) and
/// where its implementation starts (`Declaration::body_range`), so deriving
/// the header here, once, keeps a match on language out of this walk.
pub(crate) fn callable_signature(
    declaration: &Declaration,
    item_range: ByteRange,
    text: &str,
    language: &Language,
) -> Option<Signature> {
    if !declaration.kinds.contains(&SymbolKind::Callable) {
        return None;
    }
    let start = usize::try_from(item_range.start).ok()?;
    let display = match declaration.body_range {
        Some(body_range) => {
            let end = usize::try_from(body_range.start)
                .unwrap_or(text.len())
                .min(text.len());
            text.get(start..end)?.trim_end()
        }
        None => bodyless_display(text.get(start..usize::try_from(item_range.end).ok()?)?),
    };
    Some(Signature {
        display: display.to_owned(),
        links: Vec::new(),
        language: language.clone(),
        receiver: None,
        parameters: Vec::new(),
        returns: Vec::new(),
        type_parameters: Vec::new(),
        throws: Vec::new(),
        effects: Vec::new(),
        extensions: Extensions(std::collections::BTreeMap::new()),
    })
}

pub(crate) fn qualify(separator: &str, parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.into()
    } else {
        format!("{parent}{separator}{name}")
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use rift_core::ProjectPath;
    use tree_sitter::{Node, Parser};

    use super::{Declaration, GrammarRules, Visited, extract_with_visits};
    use crate::failure::RiftError;
    use crate::provider::{SyntaxLimits, SyntaxSource};
    use crate::{ShippedLanguage, SyntaxNames};

    /// Rules that compare every visited syntax element's recorded parent and previous
    /// sibling with the ones tree-sitter computes itself, and declare nothing.
    #[derive(Debug)]
    struct LinkOracle {
        compared: Cell<usize>,
        names: SyntaxNames,
    }

    impl GrammarRules for LinkOracle {
        fn declaration(
            &self,
            visited: Visited<'_, '_>,
            text: &str,
        ) -> Result<Option<Declaration>, RiftError> {
            let syntax_element = visited.syntax_element();
            let spelling = text.get(syntax_element.byte_range()).unwrap_or_default();
            assert_eq!(
                self.names
                    .grammar()
                    .node_kind_for_id(syntax_element.kind_id()),
                Some(syntax_element.kind()),
                "the retained grammar must preserve the parsed syntax element's spelling: text={spelling:?}",
            );
            assert_eq!(
                visited.parent().map(Visited::syntax_element),
                syntax_element.parent(),
                "the recorded parent must be tree-sitter's parent: kind={}, text={spelling:?}",
                syntax_element.kind(),
            );
            assert_eq!(
                visited.previous_sibling().map(Visited::syntax_element),
                syntax_element.prev_sibling().filter(Node::is_named),
                "the recorded previous sibling must be tree-sitter's previous sibling when \
                 that sibling is named: kind={}, text={spelling:?}",
                syntax_element.kind(),
            );
            self.compared.set(self.compared.get() + 1);
            Ok(None)
        }

        fn container_name(&self, _syntax_element: Node<'_>, _text: &str) -> Option<String> {
            None
        }

        fn declaration_start(&self, visited: Visited<'_, '_>, _text: &str) -> usize {
            visited.syntax_element().start_byte()
        }

        fn qualification_separator(&self) -> &'static str {
            "::"
        }
    }

    /// Walks `text` parsed with `grammar` and returns how many syntax elements the
    /// oracle compared.
    fn compared_syntax_elements(
        grammar: &tree_sitter::Language,
        shipped: ShippedLanguage,
        text: &str,
    ) -> usize {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::compared_syntax_elements").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let mut parser = Parser::new();
        parser
            .set_language(grammar)
            .expect("the pinned grammar must load");
        let tree = parser.parse(text, None).expect("the fixture must parse");
        let path = ProjectPath::new("fixture").expect("valid fixture path");
        let source = SyntaxSource {
            path: &path,
            text,
            identity: Some(&fixture_file_key_1),
        };
        let language = shipped.language();
        let oracle = LinkOracle {
            compared: Cell::new(0),
            names: SyntaxNames::new(&language).expect("a shipped grammar has names"),
        };
        let (_, visits) = extract_with_visits(
            tree.root_node(),
            source,
            SyntaxLimits::default(),
            &language,
            &oracle,
            None,
        )
        .expect("the fixture must walk");
        let mut pending = vec![tree.root_node()];
        let mut cursor = tree.root_node().walk();
        while let Some(element) = pending.pop() {
            if element.start_byte() < element.end_byte() {
                let range = super::byte_range(element).expect("fixture range");
                assert_eq!(
                    visits.containing(range).map(Visited::syntax_element),
                    tree.root_node()
                        .named_descendant_for_byte_range(element.start_byte(), element.end_byte()),
                    "cached range lookup must select the compiler's named owner",
                );
            }
            pending.extend(element.children(&mut cursor));
        }
        oracle.compared.get()
    }

    #[test]
    fn recorded_parents_and_siblings_match_tree_sitter_across_grammars() {
        let fixtures: [(tree_sitter::Language, ShippedLanguage, &str); 9] = [
            (
                tree_sitter_rust::LANGUAGE.into(),
                ShippedLanguage::Rust,
                "//! Crate docs.\n/// Doc.\n#[derive(Debug)]\npub struct Beacon;\n\n\
                 impl Beacon {\n    /// Method.\n    pub fn beam(&self) {}\n}\n\
                 fn broken( {\n",
            ),
            (
                tree_sitter_javascript::LANGUAGE.into(),
                ShippedLanguage::JavaScript,
                "/** Doc. */\nexport const beacon = () => 1;\n// note\n\
                 class Beacon { /** Method. */ beam() {} }\nmodule.exports = { beacon };\n",
            ),
            (
                tree_sitter_python::LANGUAGE.into(),
                ShippedLanguage::Python,
                "@decorated\ndef beacon():\n    \"Doc.\"\n    return 1\n\n\
                 class Beacon:\n    LIGHT = 1\n",
            ),
            (
                tree_sitter_md::LANGUAGE.into(),
                ShippedLanguage::Markdown,
                "# Beacon\n\nText.\n\nLoose\n---\n\n- item\n- item\n",
            ),
            (
                tree_sitter_typescript::language_typescript(),
                ShippedLanguage::TypeScript,
                "export interface Beacon { beam<T>(value: T): T; }\nconst light = { beam: 1 };\n",
            ),
            (
                tree_sitter_typescript::language_tsx(),
                ShippedLanguage::TypeScriptTsx,
                "export const Beacon = () => <section light={1}><span>beam</span></section>;\n",
            ),
            (
                tree_sitter_json::LANGUAGE.into(),
                ShippedLanguage::Json,
                "{\"beacon\": {\"beam\": [1, true, null]}, \"light\": 2}\n",
            ),
            (
                tree_sitter_yaml::LANGUAGE.into(),
                ShippedLanguage::Yaml,
                "beacon:\n  beam: [one, two]\n  light: true\nother:\n  - key: value\n",
            ),
            (
                tree_sitter_toml_ng::LANGUAGE.into(),
                ShippedLanguage::Toml,
                "[beacon]\nbeam = [1, 2]\nlight = true\n[other]\nname = \"value\"\n",
            ),
        ];
        for (grammar, shipped, text) in &fixtures {
            let compared = compared_syntax_elements(grammar, *shipped, text);
            let name = shipped.language().name;
            assert!(
                compared > 10,
                "the oracle must compare the fixture's syntax_elements: language={name}, \
                 compared={compared}"
            );
        }
    }
}
