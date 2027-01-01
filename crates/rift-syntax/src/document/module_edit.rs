//! Which names of an ECMAScript module an edit can change for the files that import it.
//!
//! A file that imports from a module asks it for names: an export, and the declaration that
//! stands behind it. From there it reads on inside the module, and always by a name: the
//! type a function returns, the base of a class, the value of a constant. So the top level
//! statements of a module form a graph. A statement declares names and mentions names, and
//! what it states of its own names depends on the statements that declare what it mentions.
//! An edit reaches the names its statements declare, and from them every name of a statement
//! that mentions one of these.
//!
//! Two kinds of statement reach further. One that writes a member (`Alias.run = value`)
//! changes whatever its names lead to. One that exports everything of another module passes
//! on names that no text here states. The edit tells which of these came and went, and who
//! can look into the other modules decides which names that changes.
//!
//! The names are taken from the syntax, more of them than needed where that is simpler. An
//! edit whose reach is not known this way states none, and its file counts as changed.

use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::language::ShippedLanguage;
use tree_sitter::{Node, Parser, Tree};

use super::{ByteRange, SyntaxFacts};
use crate::static_analysis::text_at;
use crate::{
    EcmaScriptDocTag, EcmaScriptKeyword, EcmaScriptNodeKind as Kind, EcmaScriptToken,
    EcmaScriptWellKnownName, StaticBindingKind, StaticFacts, SyntaxExportKind, SyntaxNames,
};

/// What an edit of an ECMAScript module leaves of the names other files ask it for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleEdit {
    /// The names that can stand for something else now, exported or declared.
    reached: BTreeSet<Box<str>>,
    /// The modules of which the module no longer exports everything, or no longer in the
    /// same way: each as the statement writes it, without quotes.
    stars_gone: BTreeSet<Box<str>>,
    /// The modules of which it exports everything now, and did not, or not in the same way.
    stars_came: BTreeSet<Box<str>>,
    kept: Vec<(ByteRange, ByteRange)>,
}

impl ModuleEdit {
    /// Whether the module can export something else under `name`, or nothing where it had
    /// something. What it exports of the modules in [`Self::stars_gone`] and
    /// [`Self::stars_came`] is not counted.
    #[must_use]
    pub fn reaches_export(&self, name: &str) -> bool {
        self.reached.contains(name)
    }

    /// The modules of which it no longer exports everything. One that is exported only for
    /// its types now, or no longer only for these, is here and in [`Self::stars_came`].
    pub fn stars_gone(&self) -> impl Iterator<Item = &str> {
        self.stars_gone.iter().map(AsRef::as_ref)
    }

    /// The modules of which it exports everything now, and did not.
    pub fn stars_came(&self) -> impl Iterator<Item = &str> {
        self.stars_came.iter().map(AsRef::as_ref)
    }

    /// Whether the declaration with this qualified name can differ from what it was.
    #[must_use]
    pub fn reaches_declaration(&self, qualified_name: &str) -> bool {
        let top = head(qualified_name);
        top.is_empty() || self.reached.contains(top)
    }

    /// The statements that stand in both versions with the same text, in their order: the
    /// range of each before the edit and after it.
    #[must_use]
    pub fn kept(&self) -> &[(ByteRange, ByteRange)] {
        &self.kept
    }
}

/// The name at the top level of a file that holds the declaration with a qualified name.
fn head(qualified_name: &str) -> &str {
    qualified_name.split('.').next().unwrap_or_default()
}

/// The names written in `text`, whatever stands between them.
pub(super) fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|character: char| !(character.is_alphanumeric() || matches!(character, '_' | '$')))
        .filter(|word| !word.is_empty())
}

/// What a statement writes besides the names it declares.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Writes {
    #[default]
    Nothing,
    /// Members of `this`, which the bases of its classes can hold as well.
    Own,
    /// A member of any value its names lead to.
    Any,
}

/// The code of one statement, or one name in the clause of an import or export statement.
#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "five independent things the code of one statement does"
)]
struct Piece<'source> {
    declares: BTreeSet<&'source str>,
    mentions: BTreeSet<&'source str>,
    /// The names of members, and the strings that can be one. They lead to no statement.
    members: BTreeSet<&'source str>,
    /// Its code names `exports`, or `module`.
    names_exports: bool,
    names_module: bool,
    /// It has an `async` function, whose calls give a `Promise` that no text names.
    is_async: bool,
    /// What the headers of its classes name.
    bases: BTreeSet<&'source str>,
    writes: Writes,
    /// A write whose target is not a plain name or member. It counts for every name of the
    /// file.
    writes_unknown: bool,
    /// It adds to another module or to the global scope. Other files read that by names they
    /// do not import from here.
    augments: bool,
    /// Present for a name in a clause.
    clause: Option<Clause<'source>>,
}

/// The text that gives a name in a clause its meaning: its node, and the statement in front
/// of and behind the clause. Two equal ones state the same.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Clause<'source> {
    kind: Kind,
    text: &'source str,
    opening: &'source str,
    closing: &'source str,
}

/// A top level statement with the comments in front of it.
struct Statement<'source> {
    /// From the end of the statement before it.
    region: ByteRange,
    text: &'source str,
    pieces: Vec<Piece<'source>>,
    /// Directives say how the whole file is read.
    is_directive: bool,
}

/// A statement that exports everything of another module. What else it writes, as its quotes
/// or a comment, changes nothing.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Star<'source> {
    module: &'source str,
    type_only: bool,
}

/// One version of the module.
struct Module<'source> {
    statements: Vec<Statement<'source>>,
    stars: BTreeSet<Star<'source>>,
    /// The targets of every assignment. A name written anywhere in the file counts as
    /// written wherever the same name is read.
    targets: BTreeSet<&'source str>,
    /// The names of the top level that are written after their declaration.
    written: BTreeSet<&'source str>,
    /// The declarations that are exported since the file exports nothing by a statement.
    implicit: BTreeSet<&'source str>,
}

fn range_of(node: Node<'_>) -> ByteRange {
    let range = node.byte_range();
    ByteRange {
        start: range.start as u64,
        end: range.end as u64,
    }
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.children(&mut cursor).collect()
}

fn kind(node: Node<'_>) -> Option<Kind> {
    Kind::parse(node.kind())
}

/// Visits the nodes without children at and below `node`. The depth is up to the source, so
/// the walk is no recursion.
fn leaves<'tree>(node: Node<'tree>, mut visit: impl FnMut(Node<'tree>)) {
    let mut cursor = node.walk();
    loop {
        if cursor.goto_first_child() {
            continue;
        }
        visit(cursor.node());
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

fn is_name(node: Node<'_>) -> bool {
    node.is_named()
        && matches!(
            kind(node),
            Some(
                Kind::Identifier
                    | Kind::TypeIdentifier
                    | Kind::ShorthandPropertyIdentifier
                    | Kind::ShorthandPropertyIdentifierPattern
            )
        )
}

impl<'source> Piece<'source> {
    /// Takes the names of a documentation comment, which JavaScript reads types from. Some
    /// tags declare the name behind them.
    fn document(&mut self, text: &'source str) {
        if !text.starts_with(EcmaScriptToken::JsDocOpen.as_str()) {
            return;
        }
        let declares = text.split('@').skip(1).any(|tag| {
            let tag = words(tag).next().unwrap_or_default();
            EcmaScriptKeyword::Import.matches(tag)
                || matches!(
                    EcmaScriptDocTag::parse(tag),
                    Some(EcmaScriptDocTag::Typedef | EcmaScriptDocTag::Callback)
                )
        });
        self.mentions.extend(words(text));
        if declares {
            self.declares.extend(words(text));
        }
    }

    /// Takes every name below `node`; `None` when one is written with an escape.
    fn mention(&mut self, node: Node<'_>, source: &'source str) -> Option<()> {
        let mut has_escape = false;
        leaves(node, |leaf| {
            let text = text_at(source, range_of(leaf)).unwrap_or_default();
            if is_name(leaf) {
                has_escape |= text.contains('\\');
                self.names_exports |= EcmaScriptWellKnownName::Exports.matches(text);
                self.names_module |= EcmaScriptWellKnownName::Module.matches(text);
                self.mentions.insert(text);
            } else if leaf.is_named() && EcmaScriptKeyword::This.matches(text) {
                self.mentions.insert(text);
            } else if kind(leaf) == Some(Kind::Comment) {
                self.document(text);
            } else if leaf.is_named() && words(text).eq([text]) {
                self.members.insert(text);
            } else if !leaf.is_named() {
                self.is_async |= EcmaScriptKeyword::Async.matches(text);
            }
        });
        (!has_escape).then_some(())
    }

    /// Takes the names a declaration binds, from the fields that hold them.
    fn declare(&mut self, declaration: Node<'_>, source: &'source str) {
        let parts = children(declaration);
        let of_kind = |found: Kind| {
            let parts = parts.iter().copied();
            parts.filter(move |part| kind(*part) == Some(found))
        };
        let mut names = Vec::new();
        names.extend(declaration.child_by_field_name("name"));
        if kind(declaration) == Some(Kind::ImportAlias) {
            // `import Alias = Space.Name` holds its name in no field.
            names.extend(of_kind(Kind::Identifier).next());
        }
        for variable in of_kind(Kind::VariableDeclarator) {
            names.extend(variable.child_by_field_name("name"));
        }
        for name in names {
            leaves(name, |leaf| {
                if is_name(leaf) {
                    self.declares.extend(text_at(source, range_of(leaf)));
                }
            });
        }
    }

    /// Takes what a declaration declares, `declare` in front of it included.
    fn declaration(&mut self, declaration: Node<'_>, source: &'source str) {
        self.declare(declaration, source);
        self.augments |= names_a_file(declaration);
        if kind(declaration) == Some(Kind::AmbientDeclaration) {
            for part in children(declaration) {
                self.augments |= names_a_file(part)
                    || !part.is_named() && EcmaScriptWellKnownName::Global.matches(part.kind());
                self.declare(part, source);
            }
        }
    }
}

/// Whether `node` is `module "name"`, which declares into the module of that name.
fn names_a_file(node: Node<'_>) -> bool {
    let name = node.child_by_field_name("name");
    matches!(kind(node), Some(Kind::Module | Kind::InternalModule))
        && name.is_some_and(|name| kind(name) == Some(Kind::String))
}

/// The name a clause writes, without the quotes of a quoted one. `None` with an escape.
fn clause_name<'source>(node: Node<'_>, source: &'source str) -> Option<&'source str> {
    let name = text_at(source, range_of(node))?.trim_matches(['"', '\'']);
    (!name.contains('\\')).then_some(name)
}

/// The pieces of an import or export statement with a clause: one for each name in it.
fn clause_pieces<'source>(
    statement: Node<'_>,
    clause: Node<'_>,
    source: &'source str,
) -> Option<Vec<Piece<'source>>> {
    let (whole, inner) = (range_of(statement), range_of(clause));
    let text = |start, end| text_at(source, ByteRange { start, end });
    let (opening, closing) = (text(whole.start, inner.start)?, text(inner.end, whole.end)?);
    let from_another = statement.child_by_field_name("source").is_some();
    let named = |node| {
        let below = children(node).into_iter();
        below.filter(|child| child.is_named() && !child.is_extra())
    };
    let mut pieces = Vec::new();
    let mut left = vec![clause];
    while let Some(node) = left.pop() {
        let (declared, mentioned) = match kind(node)? {
            Kind::ImportClause | Kind::NamedImports | Kind::ExportClause => {
                left.extend(named(node));
                continue;
            }
            Kind::Identifier => (node, None),
            Kind::NamespaceImport | Kind::NamespaceExport => (named(node).next()?, None),
            Kind::ImportSpecifier | Kind::ExportSpecifier => {
                let name = node.child_by_field_name("name")?;
                let is_local = kind(node) == Some(Kind::ExportSpecifier) && !from_another;
                let declared = node.child_by_field_name("alias").unwrap_or(name);
                (declared, is_local.then_some(name))
            }
            _ => return None,
        };
        let mut piece = Piece {
            clause: Some(Clause {
                kind: kind(node)?,
                text: text_at(source, range_of(node))?,
                opening,
                closing,
            }),
            ..Piece::default()
        };
        piece.declares.insert(clause_name(declared, source)?);
        if let Some(name) = mentioned {
            piece.mentions.insert(clause_name(name, source)?);
        }
        pieces.push(piece);
    }
    Some(pieces)
}

impl<'source> Statement<'source> {
    /// `None` for a statement whose names are not known, or that makes the file another kind
    /// of module.
    fn of(
        node: Node<'_>,
        comments: &[Node<'_>],
        region: ByteRange,
        source: &'source str,
    ) -> Option<Self> {
        let parts = children(node);
        let part = |found: Kind| {
            parts
                .iter()
                .copied()
                .find(|part| kind(*part) == Some(found))
        };
        let has_token = |text: &str| {
            let mut tokens = parts.iter().filter(|part| !part.is_named());
            tokens.any(|part| part.kind() == text)
        };
        let mut statement = Self::behind(comments, region, source)?;
        let mut code = statement.pieces.pop()?;
        let clause = match kind(node) {
            Some(Kind::ImportStatement) => {
                if part(Kind::ImportRequireClause).is_some() {
                    return None;
                }
                Some(part(Kind::ImportClause))
            }
            Some(Kind::ExportStatement) => {
                // `export = value` and `export as namespace Name`.
                if has_token(EcmaScriptToken::Equals.as_str())
                    || has_token(EcmaScriptKeyword::As.as_str())
                {
                    return None;
                }
                let clause = part(Kind::ExportClause).or_else(|| part(Kind::NamespaceExport));
                let is_star = clause.is_none() && has_token(EcmaScriptToken::Star.as_str());
                (clause.is_some() || is_star).then_some(clause)
            }
            _ => None,
        };
        if let Some(clause) = clause {
            if let Some(clause) = clause {
                statement.pieces = clause_pieces(node, clause, source)?;
            }
            statement.pieces.push(code);
            return Some(statement);
        }
        match kind(node) {
            Some(Kind::ExportStatement) => {
                if has_token(EcmaScriptKeyword::Default.as_str()) {
                    code.declares.insert(EcmaScriptKeyword::Default.as_str());
                }
                if let Some(declaration) = node.child_by_field_name("declaration") {
                    code.declaration(declaration, source);
                }
            }
            Some(Kind::ExpressionStatement) => {
                statement.is_directive |= part(Kind::String).is_some();
                // The grammar wraps `namespace Name {}` in such a statement.
                match part(Kind::InternalModule) {
                    Some(namespace) => code.declaration(namespace, source),
                    None => code.writes = Writes::Any,
                }
            }
            Some(
                Kind::AmbientDeclaration
                | Kind::Module
                | Kind::InternalModule
                | Kind::FunctionDeclaration
                | Kind::GeneratorFunctionDeclaration
                | Kind::FunctionSignature
                | Kind::ClassDeclaration
                | Kind::AbstractClassDeclaration
                | Kind::InterfaceDeclaration
                | Kind::TypeAliasDeclaration
                | Kind::EnumDeclaration
                | Kind::LexicalDeclaration
                | Kind::VariableDeclaration
                | Kind::ImportAlias,
            ) => code.declaration(node, source),
            _ => code.writes = Writes::Any,
        }
        code.mention(node, source)?;
        statement.pieces.push(code);
        Some(statement)
    }

    /// The comments alone, which can declare types: what follows the last statement.
    fn behind(comments: &[Node<'_>], region: ByteRange, source: &'source str) -> Option<Self> {
        let mut code = Piece::default();
        let mut is_directive = false;
        for comment in comments {
            let text = text_at(source, range_of(*comment))?;
            is_directive |= text.starts_with("///");
            code.document(text);
        }
        Some(Self {
            region,
            text: text_at(source, region)?,
            pieces: vec![code],
            is_directive,
        })
    }
}

fn parsed(facts: &SyntaxFacts, source: &str) -> Option<Tree> {
    let names = SyntaxNames::new(&facts.language)?;
    let mut parser = Parser::new();
    parser.set_language(names.grammar()).ok()?;
    let tree = parser.parse(source, None)?;
    (!tree.root_node().has_error()).then_some(tree)
}

impl<'source> Module<'source> {
    /// `None` when the names of a statement are not known.
    fn read(facts: &'source SyntaxFacts, source: &'source str) -> Option<Self> {
        let tree = parsed(facts, source)?;
        let root = tree.root_node();
        let mut module = Self {
            statements: Vec::new(),
            stars: BTreeSet::new(),
            targets: BTreeSet::new(),
            written: BTreeSet::new(),
            implicit: BTreeSet::new(),
        };
        let mut comments = Vec::new();
        let mut start = 0;
        for node in children(root) {
            if node.is_extra() {
                comments.push(node);
                continue;
            }
            let end = range_of(node).end;
            let region = ByteRange { start, end };
            let statement = Statement::of(node, &comments, region, source)?;
            module.statements.push(statement);
            comments.clear();
            start = end;
        }
        let end = source.len() as u64;
        let rest = Statement::behind(&comments, ByteRange { start, end }, source)?;
        module.statements.push(rest);
        module.take_facts(facts, range_of(root), source)?;
        Some(module)
    }

    fn statement_at(&self, position: u64) -> Option<usize> {
        let regions = &self.statements;
        let at = regions.partition_point(|statement| statement.region.end <= position);
        (at < regions.len()).then_some(at)
    }

    /// The code of the statement at `position`, which is the last of its pieces.
    fn code_at(&mut self, position: u64) -> Option<&mut Piece<'source>> {
        let at = self.statement_at(position)?;
        self.statements[at].pieces.last_mut()
    }

    /// Adds a name the statement at `position` declares, but for one with a clause, whose
    /// names are known.
    fn declare_at(&mut self, position: u64, name: &'source str) -> Option<()> {
        let at = self.statement_at(position)?;
        if let [code] = self.statements[at].pieces.as_mut_slice() {
            code.declares.insert(name);
        }
        Some(())
    }

    /// Adds what the captured rows state of each statement beside its own syntax.
    fn take_facts(
        &mut self,
        facts: &'source SyntaxFacts,
        file: ByteRange,
        source: &'source str,
    ) -> Option<()> {
        for export in facts.export_bindings()? {
            if export.kind == SyntaxExportKind::All && export.container.is_none() {
                let written = text_at(source, export.source?)?;
                self.stars.insert(Star {
                    module: written.get(1..written.len().checked_sub(1)?)?,
                    type_only: export.type_only,
                });
            }
        }
        let rows = facts.static_facts.as_ref()?;
        // The names bound inside a statement, with the scope of each.
        let mut inner = BTreeMap::<&str, Vec<ByteRange>>::new();
        let mut inner_names = BTreeSet::new();
        for binding in rows.bindings() {
            if matches!(binding.kind, StaticBindingKind::JavaScriptRequire { .. }) {
                return None;
            }
            let name = text_at(source, binding.name)?;
            let at = self.statement_at(binding.name.start)?;
            if binding.scope != file && self.statements[at].region.encloses(binding.scope) {
                inner.entry(name).or_default().push(binding.scope);
                inner_names.insert(binding.name);
            } else {
                self.declare_at(binding.name.start, name)?;
            }
        }
        for symbol in &facts.symbols {
            // A lookup by name counts every other declaration, also one in a function that
            // has no name.
            let is_inner = symbol.is_ecmascript_package_binding()
                && symbol.container.is_none()
                && symbol
                    .name_range
                    .is_some_and(|name| inner_names.contains(&name));
            let name = head(&symbol.qualified_name);
            if is_inner || name.is_empty() {
                continue;
            }
            if symbol.ecmascript_implicit_export {
                self.implicit.insert(name);
            }
            self.declare_at(symbol.item_range.start, name)?;
        }
        for edge in rows.heritage_edges() {
            let bases = words(text_at(source, edge.target)?);
            self.code_at(edge.target.start)?.bases.extend(bases);
        }
        for &target in rows.assignments() {
            let text = text_at(source, target)?;
            let name = words(text).next()?;
            let mut scopes = inner.get(name).into_iter().flatten();
            let is_inner = scopes.any(|scope| scope.encloses(target));
            let is_own = EcmaScriptKeyword::This.matches(name);
            self.targets.insert(text);
            if !is_inner && !is_own {
                self.written.insert(name);
            }
            let code = self.code_at(target.start)?;
            if !is_inner && !is_own {
                code.declares.insert(name);
            }
            code.writes_unknown |= text.contains(['(', '[', ']', '\\', '/']);
            if text.contains(['.', '[']) {
                let writes = if is_own { Writes::Own } else { Writes::Any };
                code.writes = code.writes.max(writes);
            }
        }
        for call in rows.calls() {
            // `Object.assign` and its like write members of what they are given.
            let callee = text_at(source, call.callee_range)?;
            let mut names = words(callee);
            if names
                .next()
                .is_some_and(|name| EcmaScriptWellKnownName::Object.matches(name))
                && names.next().is_some()
            {
                self.code_at(call.callee_range.start)?.writes = Writes::Any;
            }
        }
        Some(())
    }

    fn pieces(&self) -> impl Iterator<Item = &Piece<'source>> {
        self.statements.iter().flat_map(|held| &held.pieces)
    }

    /// Whether the code can reach what `CommonJS` exports. A write there changes names that no
    /// statement declares.
    fn reaches_commonjs(&self) -> bool {
        let exports = EcmaScriptWellKnownName::Exports.as_str();
        self.pieces().any(|piece| piece.names_exports)
            || self.pieces().any(|piece| piece.names_module)
                && self.pieces().any(|piece| piece.members.contains(exports))
    }

    /// The modules this version exports everything of, but for the stars `other` has too.
    fn stars_beside(&self, other: &Self) -> BTreeSet<Box<str>> {
        let stars = self.stars.difference(&other.stars);
        stars.map(|star| star.module.into()).collect()
    }
}

/// The statements with equal text in both versions, in one order: those in front of and
/// behind the edit, and between them each text that stands there once.
fn kept(old: &[Statement<'_>], new: &[Statement<'_>]) -> Vec<(usize, usize)> {
    let is_same = |(old, new): &(&Statement<'_>, &Statement<'_>)| old.text == new.text;
    let front = old.iter().zip(new).take_while(is_same).count();
    let behind = old[front..].iter().rev().zip(new[front..].iter().rev());
    let behind = behind.take_while(is_same).count();
    let (old_end, new_end) = (old.len() - behind, new.len() - behind);
    let mut places = BTreeMap::new();
    for (statement, at) in old[front..old_end].iter().zip(front..) {
        places
            .entry(statement.text)
            .and_modify(|place| *place = None)
            .or_insert(Some(at));
    }
    let mut pairs = (0..front).map(|at| (at, at)).collect::<Vec<_>>();
    let mut next = front;
    for (statement, at) in new[front..new_end].iter().zip(front..) {
        // Taken out, so that a second statement of the same text finds none.
        let place = places.remove(statement.text).flatten();
        if let Some(place) = place.filter(|place| *place >= next) {
            pairs.push((place, at));
            next = place + 1;
        }
    }
    pairs.extend((0..behind).map(|at| (old_end + at, new_end + at)));
    pairs
}

/// The pieces of both versions, found by the names they mention and declare.
struct Graph<'module, 'source> {
    pieces: Vec<&'module Piece<'source>>,
    mentioned: BTreeMap<&'source str, Vec<usize>>,
    declared: BTreeMap<&'source str, Vec<usize>>,
}

impl<'module, 'source> Graph<'module, 'source> {
    fn of(pieces: Vec<&'module Piece<'source>>) -> Self {
        let mut mentioned = BTreeMap::<_, Vec<_>>::new();
        let mut declared = BTreeMap::<_, Vec<_>>::new();
        for (at, piece) in pieces.iter().enumerate() {
            for name in &piece.mentions {
                mentioned.entry(*name).or_default().push(at);
            }
            for name in &piece.declares {
                declared.entry(*name).or_default().push(at);
            }
        }
        // Whether `Promise` is the global one decides what a call of an `async` function
        // gives. Only a file that declares the name in one of the versions can change that.
        let promise = EcmaScriptWellKnownName::Promise.as_str();
        if declared.contains_key(promise) {
            let is_async = |at: &usize| pieces[*at].is_async;
            let asynchronous = (0..pieces.len()).filter(is_async);
            mentioned.entry(promise).or_default().extend(asynchronous);
        }
        Self {
            pieces,
            mentioned,
            declared,
        }
    }

    /// The names that `names` and the pieces at `changed` reach; `None` when one of the
    /// pieces on the way adds to another module. Each name and piece is taken once.
    fn reached(
        &self,
        mut changed: Vec<usize>,
        mut names: Vec<&'source str>,
    ) -> Option<BTreeSet<&'source str>> {
        let mut reached = BTreeSet::new();
        // The names whose values a write can have reached, with all these lead to.
        let mut led = BTreeSet::new();
        let mut leading = Vec::new();
        let mut is_done = vec![false; self.pieces.len()];
        loop {
            if let Some(name) = names.pop() {
                if reached.insert(name) {
                    changed.extend(self.mentioned.get(name).into_iter().flatten());
                }
            } else if let Some(name) = leading.pop() {
                if led.insert(name) {
                    names.push(name);
                    for &at in self.declared.get(name).into_iter().flatten() {
                        leading.extend(self.pieces[at].mentions.iter().copied());
                    }
                }
            } else if let Some(at) = changed.pop() {
                if std::mem::replace(&mut is_done[at], true) {
                    continue;
                }
                let piece = self.pieces[at];
                if piece.augments {
                    return None;
                }
                names.extend(piece.declares.iter().copied());
                match piece.writes {
                    Writes::Nothing => {}
                    Writes::Own => leading.extend(piece.bases.iter().copied()),
                    Writes::Any => leading.extend(piece.mentions.iter().copied()),
                }
            } else {
                return Some(reached);
            }
        }
    }
}

/// Whether the file is a module by its own statements, and nothing in it hides a name.
fn is_plain_module(facts: &SyntaxFacts) -> bool {
    let is_plain = |rows: &StaticFacts| {
        rows.has_javascript_module_statement()
            && rows.commonjs_writes().is_empty()
            && rows.commonjs_export().is_none()
            && !rows.has_commonjs_expression_export()
            && rows.unsupported_bindings().is_empty()
            && rows.conditional_items().is_empty()
    };
    !facts.has_errors
        && facts.left_out_declarations == 0
        && facts.static_facts.as_ref().is_some_and(is_plain)
}

impl SyntaxFacts {
    /// The names an edit from `old_source` to `new_source` reaches, for an ECMAScript module
    /// both parses read without an error. `None` when that is not known, as for a file that
    /// is no module by its statements, or an edit of what it adds to the global scope.
    ///
    /// These facts must come from `old_source` and `new` from `new_source`; the sources are
    /// compared statement by statement, with no digest.
    #[must_use]
    pub fn module_edit(
        &self,
        old_source: &str,
        new: &Self,
        new_source: &str,
    ) -> Option<ModuleEdit> {
        let language = ShippedLanguage::of(&self.language);
        if !language.is_some_and(ShippedLanguage::is_ecmascript)
            || new.language != self.language
            || self.syntax_limits.is_none()
            || new.syntax_limits != self.syntax_limits
            || !is_plain_module(self)
            || !is_plain_module(new)
        {
            return None;
        }
        let before = Module::read(self, old_source)?;
        let now = Module::read(new, new_source)?;
        if before.reaches_commonjs() || now.reaches_commonjs() {
            return None;
        }
        let pairs = kept(&before.statements, &now.statements);
        let (held, holds): (BTreeSet<_>, BTreeSet<_>) = pairs.iter().copied().unzip();
        let beside = |statements: &'_ [Statement<'_>], kept: &BTreeSet<usize>| {
            (0..statements.len())
                .filter(|at| !kept.contains(at))
                .collect::<Vec<_>>()
        };
        let gone = beside(&before.statements, &held);
        let gone = gone.iter().map(|at| &before.statements[*at]);
        let came = beside(&now.statements, &holds);
        let came = came.iter().map(|at| &now.statements[*at]);
        if gone
            .clone()
            .chain(came.clone())
            .any(|held| held.is_directive)
        {
            return None;
        }
        // A name that stays as it is in an edited clause.
        let old_clauses = gone.clone().flat_map(|held| &held.pieces);
        let old_clauses = old_clauses
            .filter_map(|piece| piece.clause)
            .collect::<BTreeSet<_>>();
        let new_clauses = came.clone().flat_map(|held| &held.pieces);
        let new_clauses = new_clauses
            .filter_map(|piece| piece.clause)
            .collect::<BTreeSet<_>>();
        let mut pieces = gone
            .chain(came)
            .flat_map(|held| &held.pieces)
            .filter(|piece| {
                piece.clause.is_none_or(|clause| {
                    !old_clauses.contains(&clause) || !new_clauses.contains(&clause)
                })
            })
            .collect::<Vec<_>>();
        if pieces.iter().any(|piece| piece.writes_unknown) {
            return None;
        }
        let mut names = Vec::new();
        // Whether a use stands before or behind a write decides what it reads.
        for name in pieces.iter().flat_map(|piece| &piece.mentions) {
            if before.written.contains(name) || now.written.contains(name) {
                names.push(*name);
            }
        }
        let targets = before.targets.symmetric_difference(&now.targets);
        let written = targets
            .filter_map(|target| words(target).next())
            .collect::<BTreeSet<_>>();
        names.extend(&written);
        names.extend(before.implicit.symmetric_difference(&now.implicit));
        let mut changed = (0..pieces.len()).collect::<Vec<_>>();
        for module in [&before, &now] {
            pieces.extend(module.pieces());
        }
        // A written name counts for a member of that name as well.
        let of_members = pieces
            .iter()
            .enumerate()
            .filter(|(_, piece)| !piece.members.is_disjoint(&written));
        changed.extend(of_members.map(|(at, _)| at));
        let reached = Graph::of(pieces).reached(changed, names)?;
        Some(ModuleEdit {
            reached: reached.into_iter().map(Box::from).collect(),
            stars_gone: before.stars_beside(&now),
            stars_came: now.stars_beside(&before),
            kept: pairs
                .into_iter()
                .map(|(old, new)| (before.statements[old].region, now.statements[new].region))
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rift_core::ProjectPath;

    use super::ModuleEdit;
    use crate::{SyntaxFacts, SyntaxLimits, SyntaxSource};

    const SHARED: &str = "import { base } from './base';\n\n\
        export interface Kind { size: number }\n\n\
        export interface Kind { more: string }\n\n\
        export class Store {\n  size = 0;\n  read(): Kind { return helper(); }\n}\n\n\
        function helper(): Kind { return base(); }\n\n\
        export const alias = Store;\n\n\
        export default Store;\n\n\
        export { helper as renamed };\n\n\
        export function apart(value: number) {\n  const local = value;\n  return local;\n}\n\n\
        export * from './others';\n";

    fn facts(path: &str, source: &str) -> Arc<SyntaxFacts> {
        let key = rift_core::FileKey::released(
            concat!(module_path!(), "::facts").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );
        let extension = path.rsplit_once('.').expect("an extension").1;
        let path = ProjectPath::new(path).expect("valid path");
        crate::registry::provider_for_extension(extension)
            .expect("a provider claims the extension")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&key),
                },
                SyntaxLimits::default(),
            )
            .expect("the fixture parses")
            .shared_facts()
    }

    fn edited(path: &str, source: &str, edits: &[(&str, &str)]) -> Option<ModuleEdit> {
        let mut after = source.to_owned();
        for (old, new) in edits {
            assert!(after.contains(old), "{old}");
            after = after.replacen(old, new, 1);
        }
        facts(path, source).module_edit(source, &facts(path, &after), &after)
    }

    fn reached<'name>(edits: &[(&str, &str)], names: &[&'name str]) -> Vec<&'name str> {
        let edit = edited("src/shared.ts", SHARED, edits)
            .unwrap_or_else(|| panic!("a known edit: {edits:?}"));
        let names = names.iter().copied();
        names.filter(|name| edit.reaches_export(name)).collect()
    }

    /// The names other files can ask [`SHARED`] for. It has no `missing`, though the module
    /// it exports everything of may.
    const NAMES: [&str; 8] = [
        "Kind", "Store", "alias", "default", "renamed", "apart", "fresh", "missing",
    ];

    #[test]
    fn an_edit_reaches_the_names_that_lead_to_its_statements() {
        type Case<'a> = (&'a [(&'a str, &'a str)], &'a [&'a str]);
        let of_kind = ["Kind", "Store", "alias", "default", "renamed"];
        let cases: [Case<'_>; 12] = [
            (&[("value: number", "value: string")], &["apart"]),
            (&[("return local", "return local + 1")], &["apart"]),
            // Two declarations of one name are one thing to its readers.
            (&[("size: number", "size: string")], &of_kind),
            (
                &[("export interface Kind { more: string }\n\n", "")],
                &of_kind,
            ),
            (
                &[("return base()", "return base")],
                &["Store", "alias", "default", "renamed"],
            ),
            (&[("alias = Store", "alias = apart")], &["alias"]),
            (&[("default Store", "default apart")], &["default"]),
            (
                &[("helper as renamed", "helper as fresh")],
                &["renamed", "fresh"],
            ),
            // A new name, also far from an import it needs.
            (
                &[(
                    "export const alias",
                    "export function fresh() {}\n\nexport const alias",
                )],
                &["fresh"],
            ),
            (
                &[
                    ("{ base }", "{ base, more }"),
                    ("return local", "return more(local)"),
                ],
                &["apart"],
            ),
            (
                &[("import { base }", "import { run as base }")],
                &["Store", "alias", "default", "renamed"],
            ),
            // Which names come from another module is not known here.
            (&[("'./others'", "'./more'")], &[]),
        ];
        for (edits, expected) in cases {
            assert_eq!(reached(edits, &NAMES), expected, "{edits:?}");
        }
    }

    #[test]
    fn an_edit_states_the_modules_it_exports_everything_of_or_no_longer() {
        const STAR: &str = "export * from './others';\n";
        type Case<'a> = ((&'a str, &'a str), &'a [&'a str], &'a [&'a str]);
        let cases: [Case<'_>; 9] = [
            (("'./others'", "'./more'"), &["./others"], &["./more"]),
            ((STAR, ""), &["./others"], &[]),
            (
                (STAR, "export * from './others';\nexport * from './more';\n"),
                &[],
                &["./more"],
            ),
            // It exports the types of the module before and after, and no longer its values.
            (
                (STAR, "export type * from './others';\n"),
                &["./others"],
                &["./others"],
            ),
            // One name for the whole module, which is no name of that module.
            (
                (STAR, "export * as others from './others';\n"),
                &["./others"],
                &[],
            ),
            // The same module, written otherwise, twice or elsewhere.
            ((STAR, "export * from \"./others\";\n"), &[], &[]),
            ((STAR, "// All.\nexport * from './others'\n"), &[], &[]),
            (
                (
                    STAR,
                    "export * from './others';\nexport * from './others';\n",
                ),
                &[],
                &[],
            ),
            (("{ base }", "{ base, more }"), &[], &[]),
        ];
        for (edit, gone, came) in cases {
            let found = edited("src/shared.ts", SHARED, &[edit]).expect("a known edit");
            assert_eq!(found.stars_gone().collect::<Vec<_>>(), gone, "{edit:?}");
            assert_eq!(found.stars_came().collect::<Vec<_>>(), came, "{edit:?}");
        }
    }

    #[test]
    fn a_comment_and_a_moved_statement_reach_little() {
        let nothing: [&str; 0] = [];
        let above = [("import { base }", "// Shared.\nimport { base }")];
        assert_eq!(reached(&above, &NAMES), nothing);
        let edit = edited("src/shared.ts", SHARED, &above).expect("a known edit");
        assert_eq!(
            edit.reaches_declaration("fresh.value"),
            edit.reaches_export("fresh")
        );
        assert!(!edit.reaches_declaration("Store.read"));
        // The import statement changed its text, and the nine behind it with the end did not.
        assert_eq!(edit.kept().len(), 10);
    }

    /// `Alias.run = value` replaces `run` of the class that `Alias` holds.
    #[test]
    fn a_member_write_reaches_what_its_receiver_holds() {
        const SOURCE: &str = "export class Store { run() {} }\n\
            export class Other { run() {} }\n\
            export class Apart { run() {} }\n\
            const Alias = Other;\n\
            export function install(value) {\n  Alias.run = value;\n}\n";
        for path in ["src/shared.ts", "src/shared.js"] {
            let edits = [
                [("Alias = Other", "Alias = Store")],
                [("Alias.run = value", "Object.assign(Store, { run: value })")],
            ];
            for edit in edits {
                let found = edited(path, SOURCE, &edit).expect("a known edit");
                for name in ["Store", "install"] {
                    assert!(found.reaches_export(name), "{path}, {edit:?}, {name}");
                }
                assert!(!found.reaches_export("Apart"), "{path}, {edit:?}");
            }
        }
    }

    /// A call of an `async` function gives the `Promise` of the file, when it has one.
    #[test]
    fn a_promise_that_comes_or_goes_reaches_the_async_functions() {
        const SOURCE: &str = "export class Store {}
            export async function make() { return new Store(); }
            export const made = async () => new Store();
            export async function set(held) { return held; }
            export function apart() { return new Store(); }
";
        const NAMES: [&str; 5] = ["Store", "make", "made", "set", "apart"];
        let path = "src/shared.ts";
        for declared in [
            "interface Promise<T> {}
",
            "import { Promise } from './own';
",
        ] {
            let with = format!("{SOURCE}{declared}");
            for (before, after) in [(SOURCE, with.as_str()), (with.as_str(), SOURCE)] {
                let found = facts(path, before).module_edit(before, &facts(path, after), after);
                let found = found.expect("a known edit");
                let reached = NAMES.into_iter().filter(|name| found.reaches_export(name));
                let reached = reached.collect::<Vec<_>>();
                assert_eq!(reached, ["make", "made", "set"], "{before} to {after}");
            }
        }
        // Without one, an `async` statement that writes a member reaches no other.
        let write = [("return held", "held.size = 1; return held")];
        let found = edited(path, SOURCE, &write).expect("a known edit");
        assert!(found.reaches_export("set"));
        assert!(!found.reaches_export("make"));
    }

    /// A name written anywhere counts for the members of that name too.
    #[test]
    fn a_written_name_reaches_the_statements_with_such_a_member() {
        const SOURCE: &str = "export const tools = { inner: { run() {} } };\n\
            export function call() { tools.inner.run(); }\n\
            export function apart() { return 1; }\n\
            export function late() { let other = 1; other = 2; return other; }\n";
        let edit = [(
            "other = 1; other = 2; return other",
            "inner = 1; inner = 2; return inner",
        )];
        for path in ["src/shared.ts", "src/shared.js"] {
            let found = edited(path, SOURCE, &edit).expect("a known edit");
            for name in ["tools", "call", "late"] {
                assert!(found.reaches_export(name), "{path}, {name}");
            }
            assert!(!found.reaches_export("apart"), "{path}");
        }
    }

    #[test]
    fn an_edit_of_unknown_reach_states_none() {
        let cases = [
            (
                "export function set() { const held = module; held.exports = 1; }\n",
                ("exports = 1", "exports = 2"),
            ),
            (
                "export const a = 1;\nfunction set() { exports['b'] = 1; }\n",
                ("a = 1", "a = 2"),
            ),
            (
                "export const a = 1;\ndeclare global { interface Window { one: 1 } }\n",
                ("one: 1", "one: 2"),
            ),
            (
                "export const a = 1;\ndeclare module 'other' { const b: 1; }\n",
                ("b: 1", "b: 2"),
            ),
            (
                "/// <reference path='./one' />\nexport const a = 1;\n",
                ("./one", "./two"),
            ),
            (
                "'use strict';\nexport const a = 1;\n",
                ("'use strict';\n", ""),
            ),
            ("const a = 1;\nexport = a;\n", ("a = 1", "a = 2")),
            (
                "import b = require('./b');\nexport const a = 1;\n",
                ("a = 1", "a = 2"),
            ),
            ("const a = 1;\n", ("a = 1", "a = 2")),
            (
                "export const a = { b: 1 };\n",
                ("a = { b: 1 }", "a = { b: }"),
            ),
            (
                "const a = {};\na.b = 1;\nexport { a };\n",
                ("a.b = 1", "a['b'] = 1"),
            ),
        ];
        for (source, edit) in cases {
            assert_eq!(
                edited("src/shared.ts", source, &[edit]),
                None,
                "{source}, {edit:?}"
            );
        }
    }
}
