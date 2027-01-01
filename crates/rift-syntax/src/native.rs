//! Native declarations from C, C++, and Cython grammars.

use crate::extract::{self, Declaration, GrammarRules, Visited};
use crate::{ShippedLanguage, SyntaxDocument, SyntaxLimits, SyntaxProvider, SyntaxSource};
use rift_error::RiftError;
use rift_protocol::read::{Language, SymbolKind, SyntaxKind};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU16;
use std::rc::Rc;
use std::sync::OnceLock;
use tree_sitter::{Language as Grammar, Node};

const FUNCTION: &str = "function";
const STRUCT: &str = "struct";
const CLASS: &str = "class";
const ENUM: &str = "enum";
const NAMESPACE: &str = "namespace";
const VARIABLE: &str = "variable";
const TYPE: &str = "type";
const MACRO: &str = "macro";
const INCLUDE: &str = "include";

/// Bounded syntax provider for C, C++, or Cython sources.
#[derive(Debug, Clone)]
pub(crate) struct NativeSyntaxProvider {
    shipped: ShippedLanguage,
    language: Language,
}

impl NativeSyntaxProvider {
    pub(crate) fn new(shipped: ShippedLanguage) -> Self {
        assert!(
            matches!(
                shipped,
                ShippedLanguage::C | ShippedLanguage::Cpp | ShippedLanguage::Cython
            ),
            "native provider requires a native grammar: shipped={shipped:?}"
        );
        Self {
            shipped,
            language: shipped.language(),
        }
    }
}

impl SyntaxProvider for NativeSyntaxProvider {
    fn language(&self) -> &Language {
        &self.language
    }
    fn analyze(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
    ) -> Result<SyntaxDocument, RiftError> {
        let grammar = grammar(self.shipped);
        let rules = NativeRules {
            kinds: kinds(self.shipped),
            cython: self.shipped == ShippedLanguage::Cython,
            limits,
            carriers: RefCell::new(BTreeMap::new()),
            carriers_used: Cell::new(0),
            cython_functions: RefCell::new(BTreeMap::new()),
            cpp_locals: RefCell::default(),
            cpp_templates: RefCell::default(),
        };
        crate::parse::document(source, limits, &self.language, &grammar, &rules, &[])
    }
    fn syntax_element_kinds(&self, kind: &str) -> Vec<SyntaxKind> {
        match kind {
            "function_definition"
            | "class_definition"
            | "struct_specifier"
            | "class_specifier"
            | "enum_specifier"
            | "declaration"
            | "cvar_def"
            | "cvar_decl" => vec![SyntaxKind::Declaration],
            "preproc_include" | "include_statement" => vec![SyntaxKind::Import],
            "comment" => vec![SyntaxKind::Comment],
            _ => Vec::new(),
        }
    }
}

pub(crate) fn grammar(shipped: ShippedLanguage) -> Grammar {
    match shipped {
        ShippedLanguage::C => tree_sitter_c::LANGUAGE.into(),
        ShippedLanguage::Cpp => tree_sitter_cpp::LANGUAGE.into(),
        ShippedLanguage::Cython => tree_sitter_cython::language(),
        _ => unreachable!("native grammar requires a native language"),
    }
}

#[derive(Debug)]
struct NativeKinds {
    declarations: Vec<(u16, &'static str)>,
    scopes: Vec<u16>,
    name: NonZeroU16,
    declarator: Option<NonZeroU16>,
    body: Option<NonZeroU16>,
    path: Option<NonZeroU16>,
    identifier: u16,
    declaration_identifiers: Vec<u16>,
    qualified_identifier: Option<u16>,
    pointer_type_declarator: Option<u16>,
    cpp_block: Option<u16>,
    cpp_condition: Option<u16>,
    cpp_init: Option<u16>,
    cpp_for: Option<u16>,
    cpp_template: Option<u16>,
    function_declarator: Option<u16>,
    value_declarators: Vec<u16>,
    typed_name: Option<u16>,
    c_function: Option<u16>,
    comma: Option<u16>,
    type_modifier: Option<u16>,
}

impl NativeKinds {
    fn resolve(shipped: ShippedLanguage) -> Self {
        let grammar = grammar(shipped);
        let declarations: &[(&str, &str)] = match shipped {
            ShippedLanguage::C => &[
                ("function_definition", FUNCTION),
                ("struct_specifier", STRUCT),
                ("union_specifier", STRUCT),
                ("enum_specifier", ENUM),
                ("type_definition", TYPE),
                ("declaration", VARIABLE),
                ("preproc_def", MACRO),
                ("preproc_function_def", MACRO),
                ("preproc_include", INCLUDE),
            ],
            ShippedLanguage::Cpp => &[
                ("function_definition", FUNCTION),
                ("struct_specifier", STRUCT),
                ("union_specifier", STRUCT),
                ("class_specifier", CLASS),
                ("enum_specifier", ENUM),
                ("namespace_definition", NAMESPACE),
                ("type_definition", TYPE),
                ("alias_declaration", TYPE),
                ("declaration", VARIABLE),
                ("field_declaration", VARIABLE),
                ("preproc_def", MACRO),
                ("preproc_function_def", MACRO),
                ("preproc_include", INCLUDE),
            ],
            ShippedLanguage::Cython => &[
                ("function_definition", FUNCTION),
                ("class_definition", CLASS),
                ("cvar_def", VARIABLE),
                ("cvar_decl", VARIABLE),
                ("struct", STRUCT),
                ("cppclass", CLASS),
                ("enum", ENUM),
                ("include_statement", INCLUDE),
            ],
            _ => unreachable!("native kind table requires a native grammar"),
        };
        let scopes = declarations
            .iter()
            .filter(|(_, kind)| matches!(*kind, STRUCT | CLASS | ENUM | NAMESPACE))
            .map(|(name, _)| crate::parse::kind(&grammar, name))
            .collect();
        let cython = shipped == ShippedLanguage::Cython;
        Self {
            declarations: declarations
                .iter()
                .map(|(name, kind)| (crate::parse::kind(&grammar, name), *kind))
                .collect(),
            scopes,
            name: grammar
                .field_id_for_name("name")
                .expect("native grammar defines name field"),
            declarator: grammar.field_id_for_name("declarator"),
            body: grammar.field_id_for_name("body"),
            path: grammar.field_id_for_name("path"),
            identifier: crate::parse::kind(&grammar, "identifier"),
            declaration_identifiers: Self::declaration_identifiers(&grammar, cython),
            qualified_identifier: (shipped == ShippedLanguage::Cpp)
                .then(|| crate::parse::kind(&grammar, "qualified_identifier")),
            pointer_type_declarator: (shipped == ShippedLanguage::Cpp)
                .then(|| crate::parse::kind(&grammar, "pointer_type_declarator")),
            cpp_block: (shipped == ShippedLanguage::Cpp)
                .then(|| crate::parse::kind(&grammar, "compound_statement")),
            cpp_condition: (shipped == ShippedLanguage::Cpp)
                .then(|| crate::parse::kind(&grammar, "condition_clause")),
            cpp_init: (shipped == ShippedLanguage::Cpp)
                .then(|| crate::parse::kind(&grammar, "init_statement")),
            cpp_for: (shipped == ShippedLanguage::Cpp)
                .then(|| crate::parse::kind(&grammar, "for_statement")),
            cpp_template: (shipped == ShippedLanguage::Cpp)
                .then(|| crate::parse::kind(&grammar, "template_declaration")),
            function_declarator: (!cython)
                .then(|| crate::parse::kind(&grammar, "function_declarator")),
            value_declarators: Self::value_declarators(&grammar, shipped),
            typed_name: cython.then(|| crate::parse::kind(&grammar, "maybe_typed_name")),
            c_function: cython.then(|| crate::parse::kind(&grammar, "c_function_definition")),
            comma: cython.then(|| {
                let id = grammar.id_for_node_kind(",", false);
                assert!(
                    id != 0,
                    "shipped grammar must define extraction kind: name=,"
                );
                id
            }),
            type_modifier: cython.then(|| crate::parse::kind(&grammar, "type_modifier")),
        }
    }

    fn declaration_identifiers(grammar: &Grammar, cython: bool) -> Vec<u16> {
        let names: &[&str] = if cython {
            &["identifier"]
        } else {
            &["identifier", "field_identifier", "type_identifier"]
        };
        names
            .iter()
            .map(|name| crate::parse::kind(grammar, name))
            .collect()
    }

    fn value_declarators(grammar: &Grammar, shipped: ShippedLanguage) -> Vec<u16> {
        let names: &[&str] = match shipped {
            ShippedLanguage::C => &["pointer_declarator", "array_declarator"],
            ShippedLanguage::Cpp => &[
                "pointer_declarator",
                "array_declarator",
                "reference_declarator",
            ],
            _ => &[],
        };
        names
            .iter()
            .map(|name| crate::parse::kind(grammar, name))
            .collect()
    }

    // A recovered qualified name can hold the entire pointer declarator
    // of a function returning T*. Follow it down to the actual name.
    fn nested_name(&self, name: Node<'_>) -> bool {
        let kind = Some(name.kind_id());
        kind == self.qualified_identifier || kind == self.pointer_type_declarator
    }

    fn declared_name<'tree>(
        &self,
        syntax_element: Node<'tree>,
        limits: SyntaxLimits,
    ) -> Option<Node<'tree>> {
        self.visit_name(syntax_element, limits, |_| {})
    }

    fn visit_name<'tree>(
        &self,
        syntax_element: Node<'tree>,
        limits: SyntaxLimits,
        mut qualified: impl FnMut(Node<'tree>),
    ) -> Option<Node<'tree>> {
        if Some(syntax_element.kind_id()) == self.qualified_identifier {
            qualified(syntax_element);
        }
        if self
            .declaration_identifiers
            .contains(&syntax_element.kind_id())
        {
            return Some(syntax_element);
        }
        if let Some(name) = syntax_element.child_by_field_id(self.name.get()) {
            if self.nested_name(name) {
                return self.declarator_name(name, limits, qualified);
            }
            return Some(name);
        }
        if let Some(declarator) = self
            .declarator
            .and_then(|field| syntax_element.child_by_field_id(field.get()))
        {
            return self.declarator_name(declarator, limits, qualified);
        }
        // A field declaration can contain just a type. Its name belongs
        // to the nested enum or class. A field needs its own declarator.
        if self.qualified_identifier.is_some()
            && self
                .declarations
                .contains(&(syntax_element.kind_id(), VARIABLE))
        {
            return None;
        }
        let mut cursor = syntax_element.walk();
        syntax_element
            .named_children(&mut cursor)
            .find_map(|child| {
                if Some(child.kind_id()) == self.typed_name {
                    child.child_by_field_id(self.name.get())
                } else if child.kind_id() == self.identifier {
                    Some(child)
                } else {
                    child.child_by_field_id(self.name.get())
                }
            })
    }

    fn declarator_name<'tree>(
        &self,
        mut syntax_element: Node<'tree>,
        limits: SyntaxLimits,
        mut qualified: impl FnMut(Node<'tree>),
    ) -> Option<Node<'tree>> {
        let mut depth = 0;
        while let Some(next) = limits.advance(depth, 1, limits.syntax_depth_max()) {
            depth = next;
            if Some(syntax_element.kind_id()) == self.qualified_identifier {
                qualified(syntax_element);
            }
            if self
                .declaration_identifiers
                .contains(&syntax_element.kind_id())
            {
                return Some(syntax_element);
            }
            if let Some(name) = syntax_element.child_by_field_id(self.name.get()) {
                if self.nested_name(name) {
                    syntax_element = name;
                    continue;
                }
                return Some(name);
            }
            syntax_element = self
                .declarator
                .and_then(|field| syntax_element.child_by_field_id(field.get()))
                .or_else(|| syntax_element.named_child(0))?;
        }
        None
    }

    fn function_declaration(
        &self,
        name: Node<'_>,
        carrier: Node<'_>,
        limits: SyntaxLimits,
    ) -> bool {
        let mut syntax_element = carrier;
        let mut function = false;
        let mut depth = 0;
        while let Some(next) = limits.advance(depth, 1, limits.syntax_depth_max()) {
            depth = next;
            if syntax_element == name {
                return function;
            }
            if Some(syntax_element.kind_id()) == self.function_declarator {
                function = true;
            } else if self.value_declarators.contains(&syntax_element.kind_id()) {
                function = false;
            }
            let Some(child) = syntax_element
                .child_by_field_id(self.name.get())
                .or_else(|| {
                    self.declarator
                        .and_then(|field| syntax_element.child_by_field_id(field.get()))
                })
                .or_else(|| syntax_element.named_child(0))
            else {
                return false;
            };
            syntax_element = child;
        }
        false
    }
}

fn kinds(shipped: ShippedLanguage) -> &'static NativeKinds {
    static C: OnceLock<NativeKinds> = OnceLock::new();
    static CPP: OnceLock<NativeKinds> = OnceLock::new();
    static CYTHON: OnceLock<NativeKinds> = OnceLock::new();
    match shipped {
        ShippedLanguage::C => C.get_or_init(|| NativeKinds::resolve(shipped)),
        ShippedLanguage::Cpp => CPP.get_or_init(|| NativeKinds::resolve(shipped)),
        ShippedLanguage::Cython => CYTHON.get_or_init(|| NativeKinds::resolve(shipped)),
        _ => unreachable!("native kind table requires a native language"),
    }
}

struct NativeRules {
    kinds: &'static NativeKinds,
    cython: bool,
    limits: SyntaxLimits,
    carriers: RefCell<BTreeMap<usize, BTreeSet<usize>>>,
    carriers_used: Cell<usize>,
    cython_functions: RefCell<BTreeMap<usize, bool>>,
    cpp_locals: RefCell<CppLocals>,
    cpp_templates: RefCell<Vec<Vec<std::ops::Range<usize>>>>,
}

#[derive(Default)]
struct CppLocals {
    names: BTreeMap<Rc<str>, &'static str>,
    saved: Vec<(usize, Rc<str>, Option<&'static str>)>,
}

impl CppLocals {
    fn leave_before(&mut self, start: usize) {
        while let Some((_, name, previous)) = self.saved.pop_if(|(end, ..)| *end <= start) {
            if let Some(kind) = previous {
                self.names.insert(name, kind);
            } else {
                self.names.remove(&name);
            }
        }
    }

    fn bind(&mut self, end: usize, name: &str, kind: &'static str) {
        let name = Rc::<str>::from(name);
        let previous = self.names.insert(Rc::clone(&name), kind);
        self.saved.push((end, name, previous));
    }

    fn is_variable(&self, spelling: &str) -> bool {
        #[cfg(test)]
        CPP_PROBES.set(CPP_PROBES.get() + 1);
        self.names.get(spelling) == Some(&VARIABLE)
    }
}

impl NativeRules {
    fn declaration_kind(&self, syntax_element: Node<'_>) -> Option<&'static str> {
        self.kinds
            .declarations
            .iter()
            .find_map(|(id, kind)| (*id == syntax_element.kind_id()).then_some(*kind))
    }

    fn declaration_parent<'tree>(&self, visited: Visited<'_, 'tree>) -> Option<Node<'tree>> {
        let syntax_element = visited.syntax_element();
        if self.declaration_kind(syntax_element).is_some() {
            return None;
        }
        let parent = visited.parent()?.syntax_element();
        let kind = self.declaration_kind(parent)?;
        if !matches!(kind, VARIABLE | TYPE) {
            return None;
        }
        let mut carriers = self.carriers.borrow_mut();
        let owned = carriers
            .entry(parent.id())
            .or_insert_with(|| self.additional_carriers(parent));
        owned.contains(&syntax_element.id()).then_some(parent)
    }

    fn additional_carriers(&self, parent: Node<'_>) -> BTreeSet<usize> {
        let first = self.kinds.declared_name(parent, self.limits);
        let mut cursor = parent.walk();
        let mut carriers = BTreeSet::new();
        if !cursor.goto_first_child() {
            return carriers;
        }
        while let Some(next) = self.limits.advance(
            self.carriers_used.get(),
            1,
            self.limits.syntax_elements_max(),
        ) {
            let child = cursor.node();
            let owned = if self.cython {
                child.kind_id() == self.kinds.identifier && self.follows_comma(child)
            } else {
                cursor.field_id() == self.kinds.declarator
            };
            if owned
                && self
                    .kinds
                    .declared_name(child, self.limits)
                    .is_some_and(|name| Some(name) != first)
            {
                carriers.insert(child.id());
                self.carriers_used.set(next);
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
        carriers
    }

    fn follows_comma(&self, syntax_element: Node<'_>) -> bool {
        let mut sibling = syntax_element.prev_sibling();
        let mut depth = 0;
        while let Some(next) = self
            .limits
            .advance(depth, 1, self.limits.syntax_depth_max())
        {
            depth = next;
            let Some(previous) = sibling else {
                return false;
            };
            if Some(previous.kind_id()) == self.kinds.comma {
                return true;
            }
            if Some(previous.kind_id()) != self.kinds.type_modifier {
                return false;
            }
            sibling = previous.prev_sibling();
        }
        false
    }

    // Keep the headers immediately enclosing this declaration. The walk
    // already has their parents, so no search from the file root is needed.
    fn cpp_template_headers(&self, visited: Visited<'_, '_>) {
        let mut headers = self.cpp_templates.borrow_mut();
        headers.clear();
        let mut parent = visited.parent();
        while let Some(header) = parent {
            let node = header.syntax_element();
            if Some(node.kind_id()) != self.kinds.cpp_template {
                break;
            }
            let Some(parameters) = node.child_by_field_name("parameters") else {
                break;
            };
            let mut cursor = parameters.walk();
            headers.push(
                parameters
                    .named_children(&mut cursor)
                    .filter(|item| !item.is_extra())
                    .map(|item| {
                        item.child_by_field_name("declarator")
                            .or_else(|| item.child_by_field_name("name"))
                            .or_else(|| item.named_child(0))
                            .unwrap_or(item)
                            .byte_range()
                    })
                    .collect(),
            );
            parent = header.parent();
        }
    }

    // Bind parameters on entry to the body, never at a prototype.
    fn cpp_parameters(&self, visited: Visited<'_, '_>, text: &str) {
        let body = visited.syntax_element();
        let Some(parent) = visited.parent().map(Visited::syntax_element) else {
            return;
        };
        if Some(parent.kind_id()) == self.kinds.cpp_block
            || parent.child_by_field_name("body") != Some(body)
        {
            return;
        }
        let mut next = parent.child_by_field_name("declarator");
        while let Some(node) = next {
            let Some(parameters) = node.child_by_field_name("parameters") else {
                next = node
                    .child_by_field_name("declarator")
                    .or_else(|| node.named_child(0));
                continue;
            };
            let mut locals = self.cpp_locals.borrow_mut();
            locals.leave_before(body.start_byte());
            let mut cursor = parameters.walk();
            for parameter in parameters.named_children(&mut cursor) {
                if let Some(name) = parameter
                    .child_by_field_name("declarator")
                    .and_then(|item| self.kinds.declarator_name(item, self.limits, |_| {}))
                    .filter(|item| item.kind_id() == self.kinds.identifier)
                {
                    locals.bind(body.end_byte(), &text[name.byte_range()], VARIABLE);
                }
            }
            break;
        }
    }

    // In a block, T item(arg) can parse as a prototype. If a bare
    // argument names a visible local variable, it cannot name a type.
    fn cpp_local_kind(
        &self,
        visited: Visited<'_, '_>,
        name: &str,
        kind: &'static str,
        text: &str,
    ) -> &'static str {
        let node = visited.syntax_element();
        // The first name is visited with the whole declaration. Each
        // subsequent name is visited at its own declarator.
        let (parent, declarator) = if self.declaration_kind(node).is_some() {
            (visited.parent(), node.child_by_field_name("declarator"))
        } else {
            (visited.parent().and_then(Visited::parent), Some(node))
        };
        let Some(mut parent) = parent else {
            return kind;
        };
        if Some(parent.syntax_element().kind_id()) == self.kinds.cpp_init
            && let Some(condition) = parent.parent()
        {
            parent = condition;
        }
        let block = parent.syntax_element();
        let end = if Some(block.kind_id()) == self.kinds.cpp_block
            || Some(block.kind_id()) == self.kinds.cpp_for
        {
            block.end_byte()
        } else if Some(block.kind_id()) == self.kinds.cpp_condition {
            // A name in the condition belongs to the whole statement.
            let Some(statement) = parent.parent() else {
                return kind;
            };
            statement.syntax_element().end_byte()
        } else {
            return kind;
        };
        let mut locals = self.cpp_locals.borrow_mut();
        locals.leave_before(node.start_byte());
        let mut local = kind;
        if kind == FUNCTION
            && let Some(parameters) =
                declarator.and_then(|item| item.child_by_field_name("parameters"))
        {
            let mut cursor = parameters.walk();
            for parameter in parameters.named_children(&mut cursor) {
                let Some(argument) = parameter
                    .child_by_field_name("type")
                    .filter(|ty| ty.byte_range() == parameter.byte_range())
                else {
                    continue;
                };
                let spelling = &text[argument.byte_range()];
                if locals.is_variable(spelling) {
                    local = VARIABLE;
                    break;
                }
            }
        }
        locals.bind(end, name, local);
        local
    }

    fn declaration_name<'tree>(
        &self,
        syntax_element: Node<'tree>,
        kind: &str,
    ) -> Option<Node<'tree>> {
        if kind == INCLUDE {
            return self
                .kinds
                .path
                .and_then(|field| syntax_element.child_by_field_id(field.get()))
                .or_else(|| syntax_element.named_child(0));
        }
        self.kinds.declared_name(syntax_element, self.limits)
    }
}

impl GrammarRules for NativeRules {
    fn declaration(
        &self,
        visited: Visited<'_, '_>,
        text: &str,
    ) -> Result<Option<Declaration>, RiftError> {
        let carrier = visited.syntax_element();
        if Some(carrier.kind_id()) == self.kinds.cpp_block {
            self.cpp_parameters(visited, text);
        }
        let syntax_element = self.declaration_parent(visited).unwrap_or(carrier);
        let Some(mut kind) = self.declaration_kind(syntax_element) else {
            return Ok(None);
        };
        let Some(name_syntax_element) = self.declaration_name(carrier, kind) else {
            return Ok(None);
        };
        let Some(name) = text
            .get(name_syntax_element.byte_range())
            .filter(|name| !name.is_empty())
        else {
            return Ok(None);
        };
        if self.cython && kind == VARIABLE {
            let mut functions = self.cython_functions.borrow_mut();
            let function = functions.entry(syntax_element.id()).or_insert_with(|| {
                let mut cursor = syntax_element.walk();
                syntax_element
                    .named_children(&mut cursor)
                    .any(|child| Some(child.kind_id()) == self.kinds.c_function)
            });
            if *function {
                kind = FUNCTION;
            }
        } else if kind == VARIABLE
            && self
                .kinds
                .function_declaration(name_syntax_element, carrier, self.limits)
        {
            kind = FUNCTION;
        }
        if self.kinds.cpp_block.is_some()
            && matches!(kind, FUNCTION | VARIABLE | TYPE | STRUCT | CLASS | ENUM)
        {
            self.cpp_template_headers(visited);
            kind = self.cpp_local_kind(visited, name, kind, text);
        }
        let kinds = match kind {
            FUNCTION => vec![SymbolKind::Value, SymbolKind::Callable],
            STRUCT | CLASS | ENUM | TYPE => vec![SymbolKind::Type],
            VARIABLE => vec![SymbolKind::Value],
            _ => Vec::new(),
        };
        let body_range = self
            .kinds
            .body
            .and_then(|field| syntax_element.child_by_field_id(field.get()))
            .map(extract::byte_range)
            .transpose()?;
        Ok(Some(Declaration {
            name: name.to_owned(),
            kind,
            kinds,
            visibility: None,
            body_range,
            documentation: Vec::new(),
            documentation_ranges: Vec::new(),
        }))
    }
    fn declaration_qualified_name(
        &self,
        element: Node<'_>,
        text: &str,
        parent: &str,
        name: &str,
    ) -> String {
        // Follow the declarator down to the name. Asking each name for
        // its parent would walk past earlier declarations in the file.
        if self.kinds.qualified_identifier.is_some() {
            let mut scopes = Vec::new();
            let mut enclosing = parent;
            let headers = self.cpp_templates.borrow();
            let mut templates = headers.iter().rev();
            let declared = self.kinds.visit_name(element, self.limits, |owner| {
                // Recovery can insert a missing :: between a return type
                // or an attribute and the declarator. Keep only the written
                // chain leading to the name, including a leading global ::.
                let mut cursor = owner.walk();
                if !owner.children(&mut cursor).any(|token| {
                    !token.is_missing() && token.kind() == self.qualification_separator()
                }) {
                    scopes.clear();
                    enclosing = parent;
                } else if let Some(scope) = written_scope(owner, text) {
                    // X<T> in the definition of a primary template names X.
                    // X<int> and partial specializations keep their arguments.
                    let mut written = &text[scope.byte_range()];
                    if let Some(arguments) = scope.child_by_field_name("arguments")
                        && let Some(parameters) = templates.next()
                        && !parameters.is_empty()
                        && let Some(base) = scope.child_by_field_name("name")
                    {
                        let mut cursor = arguments.walk();
                        if arguments
                            .named_children(&mut cursor)
                            .filter(|item| !item.is_extra())
                            .map(|item| &text[item.byte_range()])
                            .eq(parameters.iter().map(|range| &text[range.clone()]))
                        {
                            written = &text[base.byte_range()];
                        }
                    }
                    scopes.push(written);
                } else {
                    enclosing = "";
                }
            });
            if declared.is_some() && (!scopes.is_empty() || enclosing != parent) {
                scopes.push(name);
                return self.qualified_name(enclosing, &scopes.join("::"));
            }
        }
        self.qualified_name(parent, name)
    }

    fn container_name(&self, syntax_element: Node<'_>, text: &str) -> Option<String> {
        self.kinds
            .scopes
            .contains(&syntax_element.kind_id())
            .then(|| {
                self.kinds
                    .declared_name(syntax_element, self.limits)
                    .and_then(|name| text.get(name.byte_range()))
                    .map(str::to_owned)
            })
            .flatten()
    }
    fn declaration_start(&self, visited: Visited<'_, '_>, _: &str) -> usize {
        self.declaration_syntax_element(visited).start_byte()
    }

    fn declaration_syntax_element<'tree>(&self, visited: Visited<'_, 'tree>) -> Node<'tree> {
        self.declaration_parent(visited)
            .unwrap_or(visited.syntax_element())
    }
    fn name_range(&self, syntax_element: Node<'_>) -> Result<Option<crate::ByteRange>, RiftError> {
        self.kinds
            .declared_name(syntax_element, self.limits)
            .map(extract::byte_range)
            .transpose()
    }
    fn qualification_separator(&self) -> &'static str {
        "::"
    }
}

// A short owner can itself be the word skipped between an attribute and
// the separator. Use the identifier immediately before the written ::.
fn written_scope<'tree>(owner: Node<'tree>, text: &str) -> Option<Node<'tree>> {
    let scope = owner.child_by_field_name("scope")?;
    if owner.has_error()
        && let Some(skipped) = owner.child(1).filter(Node::is_error)
        && skipped.start_byte() >= scope.end_byte()
        && text[skipped.byte_range()]
            .chars()
            .all(crate::spelling::in_word)
    {
        return Some(skipped);
    }
    Some(scope)
}

// Admit only a calling convention between a return type and a qualified
// method. The method name, parameters and remaining header must be intact.
pub(crate) fn recovered_attribute<'text>(item: Node<'_>, text: &'text str) -> Option<&'text str> {
    let cpp = kinds(ShippedLanguage::Cpp);
    let ty = item.child_by_field_name("type")?;
    let function = item
        .child_by_field_name("declarator")
        .filter(|node| Some(node.kind_id()) == cpp.function_declarator)?;
    let name = function.child_by_field_name("declarator")?;
    let mut cursor = item.walk();
    let inserted = name
        .children(&mut cursor)
        .any(|c| c.is_missing() && c.kind() == "::");
    let method = if inserted {
        name.child_by_field_name("name")
            .filter(|child| !child.has_error())?
    } else {
        name
    };
    if Some(method.kind_id()) != cpp.qualified_identifier {
        return None;
    }
    let owner = written_scope(method, text)?;
    let attribute = text.get(ty.end_byte()..owner.start_byte())?.trim();
    if !attribute.starts_with(|c: char| c.is_ascii_uppercase())
        || !attribute
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
    {
        return None;
    }
    let body = item.child_by_field_name("body");
    [item, function, name]
        .into_iter()
        .all(|node| {
            node.children(&mut cursor).all(|child| {
                !child.has_error()
                    || Some(child) == body
                    || child == function
                    || child == name
                    || (child.is_error()
                        && (child == owner || text[child.byte_range()].trim() == attribute))
                    || (node == name && child.is_missing() && child.kind() == "::")
            })
        })
        .then_some(attribute)
}

pub(crate) fn restored_symbol_kind(name: &str) -> Option<&'static str> {
    [
        FUNCTION, STRUCT, CLASS, ENUM, NAMESPACE, VARIABLE, TYPE, MACRO, INCLUDE,
    ]
    .into_iter()
    .find(|kind| *kind == name)
}

impl crate::SyntaxSymbol {
    /// The kind that distinguishes C++ declarations with the same name.
    /// A class may be declared with one class key and defined with the other.
    #[must_use]
    pub fn cpp_identity_kind(&self) -> &'static str {
        match self.kind {
            STRUCT => CLASS,
            kind => kind,
        }
    }

    /// Whether the C grammar declares this name in the tag namespace.
    #[must_use]
    pub fn is_c_tag(&self) -> bool {
        matches!(self.kind, STRUCT | ENUM)
    }

    /// Whether the preprocessor declares this name.
    #[must_use]
    pub fn is_c_macro(&self) -> bool {
        self.kind == MACRO
    }

    /// Whether the C grammar declares this name in the ordinary identifier namespace.
    #[must_use]
    pub fn is_c_ordinary_identifier(&self) -> bool {
        matches!(self.kind, FUNCTION | VARIABLE | TYPE)
    }
}

#[cfg(test)]
std::thread_local! {
    static CPP_PROBES: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
#[test]
fn cpp_nested_prototypes_look_up_each_argument_once() {
    let path = rift_core::ProjectPath::new("blocks.cpp").expect("path");
    let provider = NativeSyntaxProvider::new(ShippedLanguage::Cpp);
    for depth in [32, 64] {
        let text = format!(
            "void g() {{ {} {} }}",
            "{ void f(int);".repeat(depth),
            "}".repeat(depth)
        );
        CPP_PROBES.set(0);
        let document = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: &text,
                    identity: None,
                },
                SyntaxLimits::DEFAULT,
            )
            .expect("nested prototypes");
        assert_eq!(
            document
                .symbols()
                .iter()
                .filter(|row| row.name == "f" && row.kind == FUNCTION)
                .count(),
            depth
        );
        assert_eq!(CPP_PROBES.get(), depth);
    }
}
