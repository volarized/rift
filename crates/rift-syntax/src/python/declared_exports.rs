//! Names a module lists in `__all__`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::num::NonZeroU16;

use rift_error::RiftError;
use tree_sitter::Node;

use super::{PythonBuiltin, PythonKeyword, PythonKinds, PythonName};
use crate::extract::byte_range;
use crate::{ByteRange, SyntaxExportBinding, SyntaxExportKind};

/// Builtin functions that read a list they receive and keep no reference to it.
const READING_BUILTINS: [PythonBuiltin; 10] = [
    PythonBuiltin::Any,
    PythonBuiltin::Dict,
    PythonBuiltin::Frozenset,
    PythonBuiltin::Len,
    PythonBuiltin::List,
    PythonBuiltin::Print,
    PythonBuiltin::Repr,
    PythonBuiltin::Set,
    PythonBuiltin::Sorted,
    PythonBuiltin::Tuple,
];

/// Ancestors a mention is classified by: its attribute, that attribute's call and statement.
const ANCESTORS: usize = 4;

/// One identifier spelled `__all__` with the elements around it, the nearest first.
struct Mention<'tree> {
    name: Node<'tree>,
    ancestors: [Option<Node<'tree>>; ANCESTORS],
}

/// The listed names after every statement that writes the list, each with its statement.
#[derive(Default)]
struct DeclaredExports<'tree, 'text> {
    /// The assignment that created the current list and the name it assigned.
    definition: Option<(Node<'tree>, Node<'tree>)>,
    /// Entries in order; a removed entry is absent.
    names: Vec<Option<(Node<'tree>, Node<'tree>)>>,
    /// Places of the entries that spell each name, in order.
    places: BTreeMap<&'text str, VecDeque<usize>>,
}

/// The unconditional module-level `from` import that binds one listed name.
#[derive(Clone, Copy)]
struct ListedImport<'tree> {
    /// The import statement, directly in the module body.
    statement: Node<'tree>,
    /// The module the statement imports from, as written.
    module: Node<'tree>,
    /// The imported name.
    name: Node<'tree>,
    /// The name the import binds: its alias, or the imported name itself.
    bound: Node<'tree>,
}

/// How one identifier spelled as a listed name meets the module's binding of that name.
enum ListedUse<'tree> {
    /// Binds the name through a `from` import directly in the module body.
    Import(ListedImport<'tree>),
    /// Reads the name, or binds it in a scope other than the module's.
    Read,
    /// Binds the name in the module's scope some other way.
    Other,
}

/// A site that binds the name an identifier spells.
enum BindingSite<'tree> {
    /// A name a `from` import directly in the module body binds.
    Import(ListedImport<'tree>),
    /// The target of `:=`, which binds in the scope around its comprehensions.
    AssignmentExpression,
    /// Any other binding site.
    Name,
}

/// The names each function or class body declares `global`, by the body's node id.
type GlobalNames<'text> = BTreeMap<usize, BTreeSet<&'text str>>;

/// The export bindings a module's `__all__` states: one for the assigned name, then one for
/// each listed name, then the re-export of each listed name an import binds.
///
/// A statement directly in the module body may assign a list or tuple of plain string
/// literals, extend it with `+=` or `extend`, or change it with `append` or `remove`. Any other
/// write, and any use that may share the list, leaves it unknown and records nothing.
///
/// A listed name that one `from` import directly in the module body binds, that nothing else
/// binds in the module's scope, and that no later star import may bind, records the binding the
/// explicit `from module import name as name` records: the module re-exports what it imported.
pub(super) fn declared_exports(
    kinds: &PythonKinds,
    root: Node<'_>,
    text: &str,
) -> Result<Vec<SyntaxExportBinding>, RiftError> {
    if !text.contains(PythonName::All.as_str()) {
        return Ok(Vec::new());
    }
    let mut declared = DeclaredExports::default();
    for mention in mentions(kinds, root, text) {
        if !kinds.apply_mention(&mention, root, text, &mut declared) {
            return Ok(Vec::new());
        }
    }
    let Some((statement, name)) = declared.definition else {
        return Ok(Vec::new());
    };
    let mut bindings = vec![binding(statement, byte_range(name)?)?];
    let mut listed = BTreeSet::new();
    for (statement, content) in declared.names.into_iter().flatten() {
        bindings.push(binding(statement, byte_range(content)?)?);
        listed.extend(text.get(content.byte_range()));
    }
    for import in kinds.listed_imports(root, text, &listed) {
        bindings.push(reexport(import)?);
    }
    Ok(bindings)
}

/// The binding of a listed name its import re-exports, shaped as the explicit
/// `from module import name as name` records it.
fn reexport(import: ListedImport<'_>) -> Result<SyntaxExportBinding, RiftError> {
    Ok(SyntaxExportBinding {
        kind: SyntaxExportKind::Named,
        range: byte_range(import.statement)?,
        local: Some(byte_range(import.name)?),
        exported: Some(byte_range(import.bound)?),
        source: Some(byte_range(import.module)?),
        container: None,
        type_only: false,
    })
}

fn binding(statement: Node<'_>, name: ByteRange) -> Result<SyntaxExportBinding, RiftError> {
    Ok(SyntaxExportBinding {
        kind: SyntaxExportKind::Named,
        range: byte_range(statement)?,
        local: Some(name),
        exported: Some(name),
        source: None,
        container: None,
        type_only: false,
    })
}

/// Every identifier spelled `__all__`, in source order. Reads each accepted syntax element once
/// and keeps the elements around the current one.
fn mentions<'tree>(kinds: &PythonKinds, root: Node<'tree>, text: &str) -> Vec<Mention<'tree>> {
    let mut found = Vec::new();
    let mut around = Vec::new();
    let mut cursor = root.walk();
    'walk: loop {
        let element = cursor.node();
        if element.kind_id() == kinds.identifier
            && text
                .get(element.byte_range())
                .is_some_and(|text| PythonName::All.matches(text))
        {
            let mut ancestors = [None; ANCESTORS];
            for (ancestor, held) in ancestors.iter_mut().zip(around.iter().rev()) {
                *ancestor = Some(*held);
            }
            found.push(Mention {
                name: element,
                ancestors,
            });
        }
        if cursor.goto_first_child() {
            around.push(element);
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                continue 'walk;
            }
            if !cursor.goto_parent() {
                break 'walk;
            }
            around.pop();
        }
    }
    found
}

impl PythonKinds {
    /// Applies one mention of `__all__`; `false` when the list it leaves is unknown.
    fn apply_mention<'tree, 'text>(
        &self,
        mention: &Mention<'tree>,
        root: Node<'tree>,
        text: &'text str,
        declared: &mut DeclaredExports<'tree, 'text>,
    ) -> bool {
        let name = mention.name;
        let [Some(parent), rest @ ..] = mention.ancestors else {
            return false;
        };
        let id = parent.kind_id();
        let left = parent.child_by_field_id(self.left.get()) == Some(name);
        if id == self.assignment && left {
            let Some(value) = parent.child_by_field_id(self.right.get()) else {
                return true;
            };
            return self
                .module_statement(&rest, root)
                .zip(self.literal_names(value, text))
                .is_some_and(|(statement, names)| {
                    declared.assign(statement, name, names);
                    true
                });
        }
        if id == self.augmented_assignment && left {
            let added = parent
                .child_by_field_id(self.operator.get())
                .is_some_and(|operator| {
                    text.get(operator.byte_range())
                        .is_some_and(|text| PythonKeyword::AddAssign.matches(text))
                });
            return added
                && self
                    .module_statement(&rest, root)
                    .zip(parent.child_by_field_id(self.right.get()))
                    .and_then(|(statement, value)| {
                        Some((statement, self.literal_names(value, text)?))
                    })
                    .is_some_and(|(statement, names)| declared.extend(statement, names));
        }
        if id == self.attribute {
            // `module.__all__` reads or writes another module's list.
            return parent.child_by_field_id(self.object.get()) != Some(name)
                || self.apply_method(parent, &rest, root, text, declared);
        }
        self.reads(name, parent, rest[0], text)
    }

    /// The import of each listed name that one `from` import directly in the module body
    /// binds, when no other identifier binds the name in the module's scope and no star import
    /// follows. The explicit `from module import name as name` is left out: it records its
    /// re-export itself.
    fn listed_imports<'tree>(
        &self,
        root: Node<'tree>,
        text: &str,
        listed: &BTreeSet<&str>,
    ) -> Vec<ListedImport<'tree>> {
        if listed.is_empty() {
            return Vec::new();
        }
        // `None` marks a name that more than one statement may bind.
        let mut found = BTreeMap::<&str, Option<ListedImport<'tree>>>::new();
        let mut wildcards = Vec::new();
        let mut globals = GlobalNames::new();
        let mut cursor = root.walk();
        'walk: loop {
            let element = cursor.node();
            let kind = element.kind_id();
            if kind == self.wildcard_import {
                wildcards.push(element.start_byte());
            } else if kind == self.identifier
                && let Some(name) = text
                    .get(element.byte_range())
                    .filter(|name| listed.contains(name))
            {
                match self.listed_use(element, root, name, text, &mut globals) {
                    ListedUse::Read => {}
                    ListedUse::Import(import) => {
                        found
                            .entry(name)
                            .and_modify(|held| *held = None)
                            .or_insert(Some(import));
                    }
                    ListedUse::Other => {
                        found.insert(name, None);
                    }
                }
            }
            if cursor.goto_first_child() {
                continue;
            }
            loop {
                if cursor.goto_next_sibling() {
                    continue 'walk;
                }
                if !cursor.goto_parent() {
                    break 'walk;
                }
            }
        }
        let spelled = |element: Node<'_>| text.get(element.byte_range());
        found
            .into_values()
            .flatten()
            .filter(|import| {
                // A star import after the import may bind the name again.
                wildcards
                    .iter()
                    .all(|&start| start < import.statement.start_byte())
                    && (import.name == import.bound
                        || spelled(import.name) != spelled(import.bound))
            })
            .collect()
    }

    /// How `identifier`, spelled `name`, meets the module's binding of that name. An
    /// identifier at no binding site reads the name, and a binding site counts only where it
    /// binds in the module's scope.
    fn listed_use<'tree, 'text>(
        &self,
        identifier: Node<'tree>,
        root: Node<'tree>,
        name: &str,
        text: &'text str,
        globals: &mut GlobalNames<'text>,
    ) -> ListedUse<'tree> {
        let Some(site) = self.binding_site(identifier, root) else {
            return ListedUse::Read;
        };
        let expression = matches!(site, BindingSite::AssignmentExpression);
        if !self.binds_in_module(identifier, expression, name, text, globals) {
            return ListedUse::Read;
        }
        match site {
            BindingSite::Import(import) => ListedUse::Import(import),
            BindingSite::AssignmentExpression | BindingSite::Name => ListedUse::Other,
        }
    }

    /// The binding site `identifier` stands at, or `None` where it reads the name: a target
    /// of an assignment, a loop, `with`, `except`, `del` or `:=`, an imported name, the name
    /// of a `def`, `class` or `type`, a `nonlocal` name, or a `match` capture.
    /// Parameters and type parameters bind in a scope of their own, never the module's, so
    /// they stand as reads here.
    fn binding_site<'tree>(
        &self,
        identifier: Node<'tree>,
        root: Node<'tree>,
    ) -> Option<BindingSite<'tree>> {
        let mut target = identifier;
        let mut holder = identifier.parent()?;
        // `a, b = ..`, `for (a, b) in ..` and `del a, b` bind each name they hold.
        while self.target_containers.contains(&holder.kind_id()) {
            target = holder;
            holder = holder.parent()?;
        }
        let id = holder.kind_id();
        let at = |field: NonZeroU16| holder.child_by_field_id(field.get()) == Some(target);
        if id == self.dotted_name {
            return self.dotted_use(holder, identifier, root);
        }
        if id == self.aliased_import {
            // In `name as alias` the alias alone is bound.
            let name = holder
                .child_by_field_id(self.name.get())
                .filter(|_| at(self.alias))?;
            let import = self.module_import(holder, name, identifier, root);
            return Some(import.map_or(BindingSite::Name, BindingSite::Import));
        }
        if id == self.named_expression && at(self.name) {
            return Some(BindingSite::AssignmentExpression);
        }
        // `name: T` without a value only annotates the name.
        let targets = (id == self.assignment
            && holder.child_by_field_id(self.right.get()).is_some())
            || id == self.augmented_assignment
            || self.loop_kinds.contains(&id);
        let binds = (targets && at(self.left))
            || ((id == self.function || id == self.class) && at(self.name))
            || self.binding_holders.contains(&id)
            // `case pattern as name`; the expression form holds its target apart.
            || (id == self.as_pattern
                && holder
                    .named_child(0)
                    .is_some_and(|pattern| pattern.kind_id() == self.case_pattern))
            || ((id == self.type_expression || id == self.generic_type)
                && Self::type_alias_name(identifier));
        binds.then_some(BindingSite::Name)
    }

    /// Whether `identifier` is the name a `type` statement declares.
    fn type_alias_name(identifier: Node<'_>) -> bool {
        std::iter::successors(identifier.parent(), Node::parent)
            .take(3)
            .any(|ancestor| {
                super::type_alias_parts(ancestor).is_some_and(|(name, _)| name == identifier)
            })
    }

    /// The binding site an identifier of the dotted name `dotted` stands at.
    fn dotted_use<'tree>(
        &self,
        dotted: Node<'tree>,
        identifier: Node<'tree>,
        root: Node<'tree>,
    ) -> Option<BindingSite<'tree>> {
        let holder = dotted.parent()?;
        // The module a `from` import reads, written plainly or after leading dots.
        if self.imported_module(holder, dotted)
            || holder
                .parent()
                .is_some_and(|statement| self.imported_module(statement, holder))
        {
            return None;
        }
        let id = holder.kind_id();
        if id == self.import_from {
            let import = self.module_import(dotted, dotted, dotted, root);
            return Some(import.map_or(BindingSite::Name, BindingSite::Import));
        }
        // `import name.sub` binds its first name, a `__future__` import binds each name, and a
        // plain name in a `match` pattern captures. In `name as alias` the alias alone is bound.
        let binds = (id == self.import_statement && dotted.named_child(0) == Some(identifier))
            || id == self.future_import
            || (dotted.named_child_count() == 1 && self.capture_patterns.contains(&id));
        binds.then_some(BindingSite::Name)
    }

    /// Whether a binding of `name` at `identifier` binds in the module's scope: outside every
    /// function, lambda and class body and every comprehension, or in a function or class body
    /// that declares the name `global`. The target of `:=` binds past its comprehensions, and
    /// module-level `if`, `try`, `for`, `while` and `with` suites stay in the module's scope.
    /// `globals` keeps the `global` names of each body already read, so each body is read once.
    fn binds_in_module<'text>(
        &self,
        identifier: Node<'_>,
        expression: bool,
        name: &str,
        text: &'text str,
        globals: &mut GlobalNames<'text>,
    ) -> bool {
        let mut inner = identifier;
        while let Some(outer) = inner.parent() {
            let id = outer.kind_id();
            let definition = id == self.function || id == self.class;
            // A definition's name, decorators and defaults stand in the scope around it.
            if (definition || id == self.lambda)
                && outer.child_by_field_id(self.body.get()) == Some(inner)
            {
                return definition
                    && globals
                        .entry(inner.id())
                        .or_insert_with(|| self.global_names(inner, text))
                        .contains(name);
            }
            if !expression && self.comprehensions.contains(&id) {
                return false;
            }
            inner = outer;
        }
        true
    }

    /// The names the suite `body` declares `global` outside the functions and classes it
    /// holds.
    fn global_names<'text>(&self, body: Node<'_>, text: &'text str) -> BTreeSet<&'text str> {
        let mut names = BTreeSet::new();
        let mut cursor = body.walk();
        let mut pending = vec![body];
        while let Some(element) = pending.pop() {
            let id = element.kind_id();
            if id == self.global_statement {
                names.extend(
                    element
                        .named_children(&mut cursor)
                        .filter_map(|declared| text.get(declared.byte_range())),
                );
            } else if id != self.function && id != self.class && id != self.lambda {
                pending.extend(element.named_children(&mut cursor));
            }
        }
        names
    }

    /// Whether `module` is the module the `from` import `statement` reads.
    fn imported_module(&self, statement: Node<'_>, module: Node<'_>) -> bool {
        statement.kind_id() == self.import_from
            && statement.child_by_field_id(self.module_name.get()) == Some(module)
    }

    /// The import of `name` that binds `bound`, when `holder`, the imported name or its
    /// `name as alias`, sits in a `from` import directly in the module body.
    fn module_import<'tree>(
        &self,
        holder: Node<'tree>,
        name: Node<'tree>,
        bound: Node<'tree>,
        root: Node<'tree>,
    ) -> Option<ListedImport<'tree>> {
        let statement = holder.parent().filter(|statement| {
            statement.kind_id() == self.import_from && statement.parent() == Some(root)
        })?;
        let module = statement.child_by_field_id(self.module_name.get())?;
        (name.named_child_count() == 1).then_some(ListedImport {
            statement,
            module,
            name,
            bound,
        })
    }

    /// Whether `name` stands where an expression reads its value without sharing the list.
    fn reads(
        &self,
        name: Node<'_>,
        parent: Node<'_>,
        holder: Option<Node<'_>>,
        text: &str,
    ) -> bool {
        let id = parent.kind_id();
        if self.loop_kinds.contains(&id) {
            return parent.child_by_field_id(self.right.get()) == Some(name);
        }
        if id == self.argument_list {
            return holder
                .and_then(|call| call.child_by_field_id(self.function_field.get()))
                .and_then(|function| text.get(function.byte_range()))
                .and_then(PythonBuiltin::parse)
                .is_some_and(|function| READING_BUILTINS.contains(&function));
        }
        self.reading_kinds.contains(&id)
    }

    /// Applies `__all__.extend([..])`, `__all__.append("..")` or `__all__.remove("..")`.
    fn apply_method<'tree, 'text>(
        &self,
        attribute: Node<'tree>,
        around: &[Option<Node<'tree>>; ANCESTORS - 1],
        root: Node<'tree>,
        text: &'text str,
        declared: &mut DeclaredExports<'tree, 'text>,
    ) -> bool {
        let [Some(call), rest @ ..] = *around else {
            return false;
        };
        if call.kind_id() != self.call
            || call.child_by_field_id(self.function_field.get()) != Some(attribute)
        {
            return false;
        }
        let Some(statement) = self.module_statement(&rest, root) else {
            return false;
        };
        let Some(arguments) = call.child_by_field_id(self.arguments.get()) else {
            return false;
        };
        let mut cursor = arguments.walk();
        let mut values = arguments
            .named_children(&mut cursor)
            .filter(|argument| !argument.is_extra());
        let (Some(value), None) = (values.next(), values.next()) else {
            return false;
        };
        let method = attribute
            .child_by_field_id(self.attribute_name.get())
            .and_then(|method| text.get(method.byte_range()));
        match method.and_then(PythonKeyword::parse) {
            Some(PythonKeyword::Extend) => self
                .literal_names(value, text)
                .is_some_and(|names| declared.extend(statement, names)),
            Some(PythonKeyword::Append) => self
                .literal_name(value, text)
                .is_some_and(|name| declared.extend(statement, vec![name])),
            Some(PythonKeyword::Remove) => self
                .literal_name(value, text)
                .is_some_and(|(_, name)| declared.remove(name)),
            _ => false,
        }
    }

    /// The expression statement of the module body that directly holds the expression whose
    /// ancestors are `around`.
    fn module_statement<'tree>(
        &self,
        around: &[Option<Node<'tree>>],
        root: Node<'tree>,
    ) -> Option<Node<'tree>> {
        let &[Some(statement), Some(body), ..] = around else {
            return None;
        };
        (statement.kind_id() == self.expression_statement && body == root).then_some(statement)
    }

    /// The string contents of a list or tuple that holds plain string literals alone.
    fn literal_names<'tree, 'text>(
        &self,
        value: Node<'tree>,
        text: &'text str,
    ) -> Option<Vec<(Node<'tree>, &'text str)>> {
        if !self.sequence_kinds.contains(&value.kind_id()) {
            return None;
        }
        let mut cursor = value.walk();
        value
            .named_children(&mut cursor)
            .filter(|element| !element.is_extra())
            .map(|element| self.literal_name(element, text))
            .collect()
    }

    /// The content of a string literal without escapes, interpolation or a prefix.
    fn literal_name<'tree, 'text>(
        &self,
        value: Node<'tree>,
        text: &'text str,
    ) -> Option<(Node<'tree>, &'text str)> {
        if value.kind_id() != self.string {
            return None;
        }
        let mut cursor = value.walk();
        let mut content = None;
        for part in value.named_children(&mut cursor) {
            if part.kind_id() == self.string_content {
                if part.named_child_count() > 0 || content.is_some() {
                    return None;
                }
                content = Some(part);
            } else if part.kind_id() == self.string_start
                && !text
                    .get(part.byte_range())?
                    .starts_with(['"', '\'', 'u', 'U', 'r', 'R'])
            {
                return None;
            }
        }
        let content = content?;
        Some((content, text.get(content.byte_range())?))
    }
}

impl<'tree, 'text> DeclaredExports<'tree, 'text> {
    fn assign(
        &mut self,
        statement: Node<'tree>,
        name: Node<'tree>,
        names: Vec<(Node<'tree>, &'text str)>,
    ) {
        self.names.clear();
        self.places.clear();
        self.definition = Some((statement, name));
        self.extend(statement, names);
    }

    /// Adds names to a list an earlier statement created.
    fn extend(&mut self, statement: Node<'tree>, names: Vec<(Node<'tree>, &'text str)>) -> bool {
        for (content, name) in names {
            self.places
                .entry(name)
                .or_default()
                .push_back(self.names.len());
            self.names.push(Some((statement, content)));
        }
        self.definition.is_some()
    }

    /// Removes the first listed name equal to `name`, as `list.remove` does.
    fn remove(&mut self, name: &str) -> bool {
        let Some(place) = self.places.get_mut(name).and_then(VecDeque::pop_front) else {
            return false;
        };
        self.names[place] = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use rift_core::ProjectPath;

    use crate::{SyntaxFacts, SyntaxLimits, SyntaxProvider, SyntaxSource};

    /// The names the export bindings of `text` spell, the assigned `__all__` first.
    fn listed(text: &str) -> Vec<String> {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::listed").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let path = ProjectPath::new("mod.py").expect("path");
        let document = crate::PythonSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("source");
        let facts = document.facts();
        assert_retained(text, facts);
        facts
            .export_bindings()
            .unwrap_or_default()
            .iter()
            .filter(|binding| binding.source.is_none())
            .map(|binding| {
                let local = binding.local.expect("listed name");
                assert_eq!(binding.exported, Some(local));
                let start = usize::try_from(local.start).expect("start");
                let end = usize::try_from(local.end).expect("end");
                text[start..end].to_owned()
            })
            .collect()
    }

    fn assert_retained(text: &str, facts: &SyntaxFacts) {
        for binding in facts.export_bindings().unwrap_or_default() {
            let local = binding.local.expect("listed name");
            assert!(binding.range.start <= local.start && local.end <= binding.range.end);
            assert!(usize::try_from(binding.range.end).expect("end") <= text.len());
        }
        let starts = facts
            .export_bindings()
            .unwrap_or_default()
            .iter()
            .map(|binding| binding.range.start)
            .collect::<Vec<_>>();
        assert!(starts.is_sorted());
    }

    #[test]
    fn literal_lists_and_their_changes_record_each_listed_name() {
        for (text, expected) in [
            ("__all__ = [\"a\", 'b']\n", vec!["a", "b"]),
            (
                "__all__ = (\n    \"a\",  # first\n    \"b\",\n)\n",
                vec!["a", "b"],
            ),
            ("__all__ = \"a\", \"b\"\n", vec!["a", "b"]),
            ("__all__: list[str] = [\"a\"]\n", vec!["a"]),
            ("__all__: list[str]\n__all__ = [\"a\"]\n", vec!["a"]),
            ("__all__ = []\n", vec![]),
            ("__all__ = [\"a\"]\n__all__ += [\"b\"]\n", vec!["a", "b"]),
            (
                "__all__ = [\"a\"]\n__all__.extend((\"b\",))\n__all__.append(\"c\")\n",
                vec!["a", "b", "c"],
            ),
            (
                "__all__ = [\"a\", \"b\"]\n__all__.remove(\"a\")\n",
                vec!["b"],
            ),
            ("__all__ = [\"a\"]\n__all__ = [\"b\"]\n", vec!["b"]),
            (
                "from .m import Name as Name\n__all__ = [\"a\"]\nfrom .n import Other as Other\n",
                vec!["a"],
            ),
            (
                "import other\n__all__ = [\"a\"]\nother.__all__ = []\ndef names(): return __all__\nfor name in __all__:\n    print(__all__, name in __all__)\ncount = len(__all__)\nmore = __all__ + other.__all__\n",
                vec!["a"],
            ),
            (
                "__all__ = [\"a\", \"b\", \"a\"]\n__all__.remove(\"a\")\n__all__.remove(\"a\")\n",
                vec!["b"],
            ),
        ] {
            let mut names = vec!["__all__".to_owned()];
            names.extend(expected.into_iter().map(str::to_owned));
            assert_eq!(listed(text), names, "{text}");
        }
    }

    #[test]
    fn lists_a_module_computes_stay_unknown() {
        for text in [
            "def run(): pass\n",
            "__all__ = names()\n",
            "__all__ = [\"a\", name]\n",
            "__all__ = [\"a\", *others]\n",
            "__all__ = [f\"a\"]\n",
            "__all__ = [b\"a\"]\n",
            "__all__ = [\"a\\n\"]\n",
            "__all__ = [\"a\"] + other.__all__\n",
            "__all__ = other = [\"a\"]\n",
            "__all__ += [\"a\"]\n",
            "__all__ = [\"a\"]\n__all__ += other.__all__\n",
            "__all__ = [\"a\"]\n__all__ *= 2\n",
            "__all__ = [\"a\"]\n__all__.extend(names)\n",
            "__all__ = [\"a\"]\n__all__.append(\"b\", \"c\")\n",
            "__all__ = [\"a\"]\n__all__.remove(\"b\")\n",
            "__all__ = [\"a\"]\n__all__.sort()\n",
            "__all__ = [\"a\"]\nextend = __all__.extend\n",
            "__all__ = [\"a\"]\n__all__[0] = \"b\"\n",
            "__all__ = [\"a\"]\ndel __all__\n",
            "__all__ = [\"a\"]\nif flag:\n    __all__ += [\"b\"]\n",
            "__all__ = [\"a\"]\ndef change():\n    global __all__\n    __all__ = []\n",
            "__all__ = [\"a\"]\ndef change():\n    __all__.append(\"b\")\n",
            "__all__ = [\"a\"]\nfrom .other import __all__\n",
            "__all__ = [\"a\"]\nfor __all__ in lists: pass\n",
            "__all__, other = [\"a\"], 1\n",
            "__all__ = [\"a\"]\nother = __all__\n",
            "__all__ = [\"a\"]\nregister(__all__)\n",
            "__all__ = [\"a\"]\nregister(names=__all__)\n",
            "__all__ = [\"a\"]\nother = (__all__, 1)\n",
            "__all__ = [\"a\"]\nother = __all__ or []\n",
        ] {
            assert_eq!(listed(text), Vec::<String>::new(), "{text}");
        }
    }
}
