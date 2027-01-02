//! Generic syntax facts one provider emits for one source file.

use rift_protocol::language::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use rift_core::{FileKey, ProjectPath, is_portable_name};
use rift_protocol::read::{
    Documentation, Language, Signature, SymbolKind, symbol_name_is_retained,
};

use crate::markdown::MarkdownFacts;
use crate::rust::{RustGrammarSyntaxKind, RustSymbolKind};

mod edit_shift;
#[cfg(test)]
mod invalid_declaration_tests;
mod module_edit;
mod python_edit;
mod python_names;
mod retained_size;
mod syntax_element_places;
mod written_names;

pub use edit_shift::{DeclarationEdit, EcmaScriptBodyEdit, EditShift, Mapped};
pub use module_edit::ModuleEdit;
pub use python_edit::PythonBodyEdit;
pub use syntax_element_places::{SyntaxHolder, SyntaxPlace, SyntaxPlaces};
pub(crate) mod rust_macros;

/// Half-open UTF-8 byte range.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct ByteRange {
    /// First included byte.
    pub start: u64,
    /// First excluded byte.
    pub end: u64,
}

impl ByteRange {
    /// Reports whether byte position belongs to range.
    #[must_use]
    pub const fn contains(self, position: u64) -> bool {
        self.start <= position && position < self.end
    }

    /// Reports whether `other` lies within this range, its ends included.
    #[must_use]
    pub const fn encloses(self, other: Self) -> bool {
        self.start <= other.start && other.end <= self.end
    }
}

/// How [`SyntaxDocument::syntax_element_at`] matches a byte range against the syntax element table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxMatch {
    /// The syntax element spans exactly the range.
    Exact,
    /// The syntax element's span contains the range.
    Enclosing,
}

/// One named syntax-tree syntax element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxElement {
    /// Grammar syntax element kind, borrowed from the provider's static grammar names.
    pub kind: &'static str,
    /// Syntax element byte range.
    pub range: ByteRange,
    /// Parent index in the document syntax element vector; `None` for the root.
    pub parent: Option<usize>,
    /// Whether the parser marked the syntax element erroneous or missing.
    pub has_error: bool,
}

/// Python overload state established from the original import and decorator.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PythonOverload {
    /// Ordinary function declaration without an overload decorator.
    Ordinary,
    /// Function body inside a checked typing branch, available to source reads.
    GuardedImplementation,
    /// Import or decorator association was not established.
    Unknown,
    /// A typing overload import supplies this decorator.
    Overload {
        /// Whole original import statement.
        import_statement: ByteRange,
        /// Imported typing module token.
        module: ByteRange,
        /// Imported overload token, absent for a module import.
        imported: Option<ByteRange>,
        /// Name bound by the import.
        binding: ByteRange,
        /// Original decorator expression, excluding the leading `@`.
        decorator: ByteRange,
    },
}

/// One named declaration extracted from a source file.
///
/// `Eq` is not derived: `signatures` and `documentation` carry
/// [`rift_protocol::read::Extensions`], whose `serde_json::Value` payload
/// implements only `PartialEq`.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct SyntaxSymbol {
    /// Declared short name.
    pub name: String,
    /// Container-qualified name. Every declaration of one symbol in the file spells it,
    /// so several declarations can share it.
    pub qualified_name: String,
    /// Position among the file's declarations spelling `qualified_name`, counted from 0
    /// in source order. With `qualified_name` it keys the declaration within its file.
    pub declaration_ordinal: usize,
    /// The containing symbol's qualified name; `None` for a declaration at
    /// the top level of the file.
    pub container: Option<String>,
    /// Complete declaration byte range, extended over attached outer
    /// attributes and outer doc comments.
    pub range: ByteRange,
    /// The item syntax element's own byte range, excluding any attached outer
    /// attributes and doc comments. Equal to `range` when nothing attaches.
    pub item_range: ByteRange,
    /// The grammar field naming this declaration, when the provider exposes one.
    pub name_range: Option<ByteRange>,
    /// The implementation part: the grammar's body or value field; `None`
    /// for a declaration without one.
    pub body_range: Option<ByteRange>,
    /// Fields that declarations of the same kind often have in common.
    #[serde(flatten)]
    pub attributes: Arc<SyntaxAttributes>,
}

impl std::ops::Deref for SyntaxSymbol {
    type Target = SyntaxAttributes;

    fn deref(&self) -> &Self::Target {
        &self.attributes
    }
}

impl std::ops::DerefMut for SyntaxSymbol {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.attributes)
    }
}

/// Declaration details shared within a file when every field agrees.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct SyntaxAttributes {
    /// The provider's kind word, such as `function`, carried on the wire
    /// unchanged.
    pub kind: &'static str,
    /// Grammar syntax element kind for the exact declaration range, when one matches.
    pub syntax_element_kind: Option<&'static str>,
    /// Portable categories this declaration falls into, in the provider's
    /// declared order.
    pub kinds: Vec<SymbolKind>,
    /// Authored visibility spelling, such as `pub(crate)`; `None` when the
    /// language states no visibility.
    pub visibility: Option<String>,
    /// Callable forms this declaration renders as: its header before the
    /// implementation, or its whole text when it has none. Empty for a
    /// declaration the grammar does not mark callable.
    pub signatures: Arc<[Signature]>,
    /// Doc comments the grammar attaches to this declaration, stripped of
    /// comment syntax. Empty when nothing attaches.
    pub documentation: Arc<[Documentation]>,
    /// Exact source ranges for attached documentation.
    pub documentation_ranges: Vec<ByteRange>,
    /// Captured Rust module path state. Missing state remains unknown when facts are restored.
    pub module_path: Option<RustModulePath>,
    /// Captured Python overload state; absent for older or other language facts.
    pub python_overload: Option<Box<PythonOverload>>,
    /// Whether a Rust impl self type has a structural, rather than path, syntax.
    pub rust_structural_impl: bool,
    /// Whether an ECMAScript declaration stands in an ambient file, module or namespace body
    /// that exports each declaration implicitly: one with no export list or assignment.
    pub ecmascript_implicit_export: bool,
}

/// Keep one example of each kind. Compare the entire value before sharing,
/// including language-specific facts. No table outlives the file walk.
fn share_attributes(symbols: &mut [SyntaxSymbol]) {
    let mut examples = HashMap::new();
    let mut signatures = None;
    let mut documentation = None;
    for symbol in symbols {
        let plain = symbol.signatures.is_empty() && symbol.documentation.is_empty();
        let key = (symbol.kind, symbol.syntax_element_kind);
        if plain
            && let Some(sample) = examples.get(&key)
            && *sample == symbol.attributes
        {
            Arc::clone_from(&mut symbol.attributes, sample);
            continue;
        }
        // Distinct declarations can still share their empty slices. Avoid
        // copying an earlier publication's attributes to do so.
        if let Some(attributes) = Arc::get_mut(&mut symbol.attributes) {
            share_empty(&mut attributes.signatures, &mut signatures);
            share_empty(&mut attributes.documentation, &mut documentation);
        }
        if plain {
            examples
                .entry(key)
                .or_insert_with(|| Arc::clone(&symbol.attributes));
        }
    }
}

fn share_empty<T>(slice: &mut Arc<[T]>, sample: &mut Option<Arc<[T]>>) {
    if slice.is_empty() {
        if let Some(held) = sample {
            Arc::clone_from(slice, held);
        } else {
            *sample = Some(Arc::clone(slice));
        }
    }
}

impl SyntaxSymbol {
    /// Whether this Rust impl owns a structural self type captured from syntax.
    #[must_use]
    pub fn is_rust_structural_impl(&self) -> bool {
        RustSymbolKind::Impl.matches(self.kind) && self.rust_structural_impl
    }

    /// Whether this is the physical name of a Python parameter.
    #[must_use]
    pub fn is_python_parameter(&self) -> bool {
        // Python declares the identifier. A JVM parameter uses the same kind
        // word on the whole parameter and belongs to its method's declarations.
        (self.kind == crate::python::PARAMETER_KIND_WORD
            && self.syntax_element_kind == Some("identifier"))
            || self.is_python_lambda_parameter()
            || self.is_python_variadic_parameter()
            || self.is_python_overload_parameter()
            || self.is_python_property_receiver()
    }

    /// Whether this parameter is declared by a Python lambda.
    #[must_use]
    pub fn is_python_lambda_parameter(&self) -> bool {
        self.kind == crate::python::LAMBDA_PARAMETER_KIND_WORD
    }

    /// Whether this parameter captures an argument list or a keyword dictionary.
    #[must_use]
    pub fn is_python_variadic_parameter(&self) -> bool {
        self.kind == crate::python::VARIADIC_PARAMETER_KIND_WORD
    }

    /// Whether this parameter belongs to one declaration of an overload family.
    #[must_use]
    pub fn is_python_overload_parameter(&self) -> bool {
        self.kind == crate::python::OVERLOAD_PARAMETER_KIND_WORD
    }

    /// Whether this parameter belongs to one contribution of a Python property.
    #[must_use]
    pub fn is_python_property_receiver(&self) -> bool {
        self.kind == crate::python::PROPERTY_RECEIVER_KIND_WORD
    }

    /// Whether this is the physical name of an authored Python loop target.
    #[must_use]
    pub fn is_python_loop_binding(&self) -> bool {
        self.kind == crate::python::LOOP_BINDING_KIND_WORD
    }

    /// Whether this is the physical name an assignment expression binds.
    #[must_use]
    pub fn is_python_assignment_expression_binding(&self) -> bool {
        self.kind == crate::python::ASSIGNMENT_EXPRESSION_BINDING_KIND
    }

    /// Whether this is the physical name of a Python comprehension target.
    #[must_use]
    pub fn is_python_comprehension_binding(&self) -> bool {
        self.kind == crate::python::COMPREHENSION_BINDING_KIND
    }

    /// Whether this is an authored ECMAScript value parameter.
    #[must_use]
    pub fn is_ecmascript_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::Parameter.as_str()
            || self.is_ecmascript_callback_parameter()
            || self.is_javascript_callback_pattern_parameter()
            || self.is_ecmascript_overload_parameter()
            || self.is_javascript_method_parameter()
            || self.is_typescript_signature_parameter()
            || self.is_javascript_scoped_function_parameter()
            || self.is_javascript_shorthand_parameter()
            || self.is_typescript_callable_type_parameter()
            || self.is_typescript_index_signature_parameter()
            || self.is_javascript_wrapped_parameter()
            || self.is_javascript_arrow_wrapped_parameter()
            || self.is_javascript_destructured_parameter()
            || self.is_typescript_destructured_parameter()
    }

    /// Whether this is a physical parameter of an ECMAScript callback.
    #[must_use]
    pub fn is_ecmascript_callback_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::CallbackParameter.as_str()
            || self.is_typescript_argument_callback_parameter()
    }

    /// Whether this is the physical formal of a written TypeScript arrow argument.
    #[must_use]
    pub fn is_typescript_argument_callback_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::TypedArgumentCallbackParameter.as_str()
    }

    /// Whether this is a written binding in a JavaScript function value's parameter pattern.
    #[must_use]
    pub fn is_javascript_callback_pattern_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::CallbackPatternParameter.as_str()
    }

    /// Whether this parameter belongs to one physical TypeScript overload.
    #[must_use]
    pub fn is_ecmascript_overload_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::OverloadParameter.as_str()
    }

    /// Whether this is a selected Cargo crate's physical source root.
    #[must_use]
    pub fn is_rust_library_root(&self) -> bool {
        RustSymbolKind::Module.matches(self.kind)
            && crate::RustSourceModule::LibraryRoot.matches(&self.qualified_name)
            && self.syntax_element_kind == Some(RustGrammarSyntaxKind::SourceFile.as_str())
    }

    /// Whether this is the checked source file of an out-of-line Rust module.
    #[must_use]
    pub fn is_rust_module_source(&self) -> bool {
        RustSymbolKind::Module.matches(self.kind)
            && crate::RustSourceModule::ModuleSource.matches(&self.qualified_name)
            && self.syntax_element_kind == Some(RustGrammarSyntaxKind::SourceFile.as_str())
    }

    /// Whether this parameter belongs to an authored JavaScript method.
    #[must_use]
    pub fn is_javascript_method_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::MethodParameter.as_str()
    }

    /// Whether this is the physical parameter of a TypeScript function signature.
    #[must_use]
    pub fn is_typescript_signature_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::SignatureParameter.as_str()
    }

    /// Whether this parameter belongs to a separately anchored JavaScript function.
    #[must_use]
    pub fn is_javascript_scoped_function_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::ScopedFunctionParameter.as_str()
    }

    /// Whether this JavaScript parameter shares its name with a shorthand property.
    #[must_use]
    pub fn is_javascript_shorthand_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::ShorthandParameter.as_str()
    }

    /// Whether this value parameter is written in a TypeScript callable type.
    #[must_use]
    pub fn is_typescript_callable_type_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::CallableTypeParameter.as_str()
            || self.is_typescript_callable_type_rest_parameter()
            || self.is_typescript_callable_type_pattern_parameter()
    }

    /// Whether a TypeScript callable type writes this parameter with a rest pattern.
    #[must_use]
    pub fn is_typescript_callable_type_rest_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::CallableTypeRestParameter.as_str()
    }

    /// Whether a TypeScript callable type writes this binding in an object pattern.
    #[must_use]
    pub fn is_typescript_callable_type_pattern_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::CallableTypePatternParameter.as_str()
    }

    /// Whether this value parameter is written in a TypeScript index signature.
    #[must_use]
    pub fn is_typescript_index_signature_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::IndexSignatureParameter.as_str()
    }

    /// Whether this is a named JavaScript defaulted or rest parameter.
    #[must_use]
    pub fn is_javascript_wrapped_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::WrappedParameter.as_str()
    }

    /// Whether this is a written defaulted or rest parameter of a named JavaScript arrow.
    #[must_use]
    pub fn is_javascript_arrow_wrapped_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::ArrowWrappedParameter.as_str()
    }

    /// Whether this is a named JavaScript object or array parameter binding.
    #[must_use]
    pub fn is_javascript_destructured_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::DestructuredParameter.as_str()
    }

    /// Whether this is a binding written in a TypeScript parameter pattern.
    #[must_use]
    pub fn is_typescript_destructured_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::TypedDestructuredParameter.as_str()
    }

    /// Whether this is the written type parameter of a TypeScript declaration.
    #[must_use]
    pub fn is_typescript_type_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::TypeParameter.as_str()
    }

    /// Whether this is the parameter declared by a TypeScript mapped type.
    #[must_use]
    pub fn is_typescript_mapped_type_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::MappedTypeParameter.as_str()
    }

    /// Whether this ECMAScript binding is published only by package analysis.
    #[must_use]
    pub fn is_ecmascript_package_binding(&self) -> bool {
        self.is_ecmascript_parameter()
            || self.is_typescript_type_parameter()
            || self.is_typescript_method_type_parameter()
            || self.is_typescript_function_type_parameter()
            || self.is_typescript_signature_type_parameter()
            || self.is_typescript_declared_signature_type_parameter()
            || self.is_typescript_inference_parameter()
            || self.is_typescript_mapped_type_parameter()
    }

    /// Whether this is the written type parameter of a TypeScript method.
    #[must_use]
    pub fn is_typescript_method_type_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::MethodTypeParameter.as_str()
    }

    /// Whether this is the written type parameter of a TypeScript function.
    #[must_use]
    pub fn is_typescript_function_type_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::FunctionTypeParameter.as_str()
    }

    /// Whether this is the written type parameter of an anonymous TypeScript signature.
    #[must_use]
    pub fn is_typescript_signature_type_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::SignatureTypeParameter.as_str()
    }

    /// Whether this is the written type parameter of a declared TypeScript function signature.
    #[must_use]
    pub fn is_typescript_declared_signature_type_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::DeclaredSignatureTypeParameter.as_str()
    }

    /// Whether this is an authored inference name in a TypeScript conditional type.
    #[must_use]
    pub fn is_typescript_inference_parameter(&self) -> bool {
        self.kind == crate::EcmaScriptSyntheticKind::InferenceParameter.as_str()
    }

    /// Whether a checked local macro emits a method at this written name.
    #[must_use]
    pub fn is_rust_macro_method(&self) -> bool {
        RustSymbolKind::Function.matches(self.kind)
            && self.syntax_element_kind == Some(RustGrammarSyntaxKind::Identifier.as_str())
            && self.container.is_some()
            && self.name_range == Some(self.item_range)
    }

    /// Whether this binding is published only by package analysis.
    #[must_use]
    pub fn is_package_binding(&self) -> bool {
        self.is_rust_local_binding()
            || self.is_rust_library_root()
            || self.is_rust_module_source()
            || self.is_rust_macro_method()
            || self.is_python_parameter()
            || self.is_python_loop_binding()
            || self.is_python_assignment_expression_binding()
            || self.kind == crate::python::SCOPED_ALIAS_KIND
            || self.is_python_comprehension_binding()
            || self.is_ecmascript_package_binding()
    }
}

/// Form of one captured export binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SyntaxExportKind {
    /// Named local export or named reexport.
    Named,
    /// All exports from another module.
    All,
    /// A namespace export from another module.
    Namespace,
    /// A default export.
    Default,
}

/// Exact source ranges retained for one export binding.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SyntaxExportBinding {
    /// Authored export form.
    pub kind: SyntaxExportKind,
    /// Complete export statement.
    pub range: ByteRange,
    /// Defining local name or imported name.
    pub local: Option<ByteRange>,
    /// Exported name, when the statement names it.
    pub exported: Option<ByteRange>,
    /// Module source token, when the statement names another module.
    pub source: Option<ByteRange>,
    /// Existing declaration container, when present.
    pub container: Option<String>,
    /// Whether the binding exports only a type.
    pub type_only: bool,
}

/// Path attributes captured for one Rust module during the original syntax walk.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RustModulePath {
    /// The semantic attribute run contains no module path or conditional path attribute.
    Absent,
    /// An accepted literal path and its exact unescaped source content.
    Literal {
        /// The path as written, relative to the folder the compiler reads it from: see
        /// [`Self::is_source_path`].
        path: String,
        /// Original literal content, before the module item.
        range: ByteRange,
    },
    /// Exact outer path attributes whose Cargo predicates decide the selected path.
    Conditional {
        /// Authored attribute ranges in source order.
        attributes: Vec<ByteRange>,
    },
    /// Unsupported or conflicting attributes prevent an established module path.
    Unknown,
}

impl RustModulePath {
    /// Whether a `#[path]` attribute can name a source file by `written`: a relative path
    /// of slash-separated segments, `.` and `..` among them.
    #[must_use]
    pub fn is_source_path(written: &str) -> bool {
        let named = written
            .split('/')
            .filter(|segment| !matches!(*segment, "." | ".."))
            .collect::<Vec<_>>();
        written.len() <= rift_core::constants::PROJECT_PATH_BYTES_MAX
            && !named.is_empty()
            && !named.contains(&"")
            && rift_core::ProjectPath::new(named.join("/")).is_ok()
    }

    /// The project file `written` names from `folder`, with each `.` and `..` applied.
    /// `None` for a path that leaves the project.
    #[must_use]
    pub fn source_file(folder: &str, written: &str) -> Option<rift_core::ProjectPath> {
        let folder = folder.split('/').filter(|segment| !segment.is_empty());
        let mut segments = folder.collect::<Vec<_>>();
        for segment in written.split('/') {
            match segment {
                "." => {}
                ".." => {
                    segments.pop()?;
                }
                segment => segments.push(segment),
            }
        }
        rift_core::ProjectPath::new(segments.join("/")).ok()
    }
}

/// Origin of syntax facts before or after framework context applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SyntaxOrigin {
    /// Facts returned by a shipped syntax provider, including its embedded languages.
    Provider,
    /// Facts assembled after framework ownership or configuration applies.
    Framework,
}

/// Captured invocation, direct module items, and optional complete direct token ranges.
pub type MacroInvocation = (ByteRange, Vec<ByteRange>, Option<Vec<ByteRange>>);

/// Place of one Rust scope row: the whole file, or the braces of an inline module body.
///
/// The file scope carries no range, so an edit elsewhere in the file leaves its row equal.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum ScopeRange {
    /// The whole source file.
    File,
    /// The original braces of an inline module body.
    Inner(ByteRange),
}

impl ScopeRange {
    /// Returns the original byte range of the scope in `source`: the whole text for the file.
    #[must_use]
    pub fn resolve(self, source: &str) -> Option<ByteRange> {
        match self {
            Self::File => Some(ByteRange {
                start: 0,
                end: u64::try_from(source.len()).ok()?,
            }),
            Self::Inner(range) => Some(range),
        }
    }

    /// Whether `position` lies in the scope. The file holds every position of its source.
    #[must_use]
    pub fn contains(self, position: u64) -> bool {
        match self {
            Self::File => true,
            Self::Inner(range) => range.contains(position),
        }
    }

    /// Whether the scope encloses `range`. The file encloses every range of its source.
    #[must_use]
    pub fn encloses(self, range: ByteRange) -> bool {
        match self {
            Self::File => true,
            Self::Inner(scope) => scope.encloses(range),
        }
    }

    /// Whether the scope encloses `other`. Only the file encloses the file.
    #[must_use]
    pub fn encloses_scope(self, other: Self) -> bool {
        match (self, other) {
            (Self::File, _) => true,
            (Self::Inner(_), Self::File) => false,
            (Self::Inner(scope), Self::Inner(range)) => scope.encloses(range),
        }
    }
}

/// Rust scope place and optional complete direct child ranges. Comments are not children.
pub type Scope = (ScopeRange, Option<Vec<ByteRange>>);

/// Immutable syntax facts and complete named syntax elements shared by documents at different paths.
///
/// The syntax element table is present while the facts come straight from a parse and absent once an
/// owner that keeps facts for long released it ([`SyntaxDocument::into_facts`]) or restored
/// facts from storage.
///
/// Equality leaves the syntax element table out: the source identity and syntax bounds the facts carry
/// decide it, so released or restored facts equal the parse they came from. `Eq` is not
/// derived: [`SyntaxSymbol`] is not `Eq`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SyntaxFacts {
    origin: SyntaxOrigin,
    language: Language,
    #[serde(skip)]
    shipped_language: Option<crate::ShippedLanguage>,
    #[serde(skip)]
    syntax_elements: Option<Arc<[SyntaxElement]>>,
    #[serde(skip_serializing_if = "SyntaxPlaces::is_empty")]
    places: SyntaxPlaces,
    symbols: Vec<SyntaxSymbol>,
    left_out_symbols: Vec<SyntaxSymbol>,
    export_bindings: Option<Vec<SyntaxExportBinding>>,
    macro_invocations: Option<Vec<MacroInvocation>>,
    scope: Option<Vec<Scope>>,
    static_facts: Option<crate::StaticFacts>,
    has_errors: bool,
    variance_errors_only: bool,
    left_out_declarations: usize,
    markdown_facts: Option<MarkdownFacts>,
    #[serde(skip)]
    source_identity: Option<FileKey>,
    #[serde(skip)]
    syntax_limits: Option<crate::SyntaxLimits>,
    #[serde(skip)]
    invalid_declarations: InvalidDeclarations,
    #[serde(skip)]
    macro_invocation_ranges: MacroInvocationRanges,
    #[serde(skip)]
    inner_attribute_ranges: InnerAttributeRanges,
    #[serde(skip)]
    kept_body_edit: KeptBodyEdit,
}

/// What a compare of one facts value with earlier facts of its file answered last
/// ([`SyntaxFacts::body_edit_from`]).
///
/// The earlier facts are known by their allocation. The weak reference holds none of their
/// rows, and no other facts take their address while it stands.
///
/// A clone starts empty, as [`InvalidDeclarations`] does.
#[derive(Debug, Default)]
struct KeptBodyEdit(Mutex<Option<(Weak<SyntaxFacts>, Option<EditShift>)>>);

impl Clone for KeptBodyEdit {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl KeptBodyEdit {
    /// The kept answer for `before`, or the one of `compare`, which is kept in its place.
    /// Another thread that asks meanwhile waits for it.
    fn answer(
        &self,
        before: &Arc<SyntaxFacts>,
        compare: impl FnOnce() -> Option<EditShift>,
    ) -> Option<EditShift> {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((earlier, answer)) = kept.as_ref()
            && std::ptr::eq(earlier.as_ptr(), Arc::as_ptr(before))
        {
            return *answer;
        }
        let answer = compare();
        *kept = Some((Arc::downgrade(before), answer));
        answer
    }

    /// The allocation of the earlier facts, once nothing else holds them.
    fn retained_size<T: get_size2::GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
        let kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let gone = kept.as_ref().is_some_and(|(earlier, _)| {
            earlier.strong_count() == 0 && tracker.track(earlier.as_ptr().cast::<()>())
        });
        let allocation = std::mem::size_of::<SyntaxFacts>() + 2 * std::mem::size_of::<usize>();
        (if gone { allocation } else { 0 }, tracker)
    }
}

/// The ranges of the inner attributes a Rust source writes for its own module, answered once
/// and kept.
///
/// A clone starts empty, as [`InvalidDeclarations`] does.
#[derive(Debug, Default)]
struct InnerAttributeRanges(std::sync::OnceLock<Option<Box<[ByteRange]>>>);

impl Clone for InnerAttributeRanges {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl InnerAttributeRanges {
    fn retained_bytes(&self) -> usize {
        let held = self.0.get().and_then(Option::as_deref);
        held.map_or(0, std::mem::size_of_val)
    }
}

/// Every Rust macro invocation range of one facts value's source, answered once and kept.
///
/// A clone starts empty, as [`InvalidDeclarations`] does.
#[derive(Debug, Default)]
struct MacroInvocationRanges(std::sync::OnceLock<(usize, Option<Arc<[ByteRange]>>)>);

impl Clone for MacroInvocationRanges {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl MacroInvocationRanges {
    fn retained_bytes(&self) -> usize {
        self.0
            .get()
            .and_then(|(_, ranges)| ranges.as_ref())
            .map_or(0, |ranges| {
                ranges
                    .len()
                    .saturating_mul(std::mem::size_of::<ByteRange>())
            })
    }
}

/// Parse-error validation of one facts value's declarations, answered once and kept.
///
/// An analysis that found an error answers it from its own tree.
///
/// A clone starts empty: a caller that copies facts through [`Arc::make_mut`] may change the
/// declarations the copy holds, so the copy validates its own.
#[derive(Debug, Default)]
struct InvalidDeclarations(
    std::sync::OnceLock<(
        crate::SyntaxLimits,
        Option<std::collections::BTreeSet<ByteRange>>,
    )>,
);

impl Clone for InvalidDeclarations {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl InvalidDeclarations {
    /// Leaves the ranges of `symbols` in a kept answer, after others were taken out.
    fn narrow(&mut self, symbols: &[SyntaxSymbol]) {
        let Some((_, invalid)) = self.0.get_mut() else {
            return;
        };
        let Some(invalid) = invalid else {
            // Fewer declarations can pass a bound that refused all of them.
            *self = Self::default();
            return;
        };
        if invalid.is_empty() {
            return;
        }
        let declared = symbols
            .iter()
            .map(|symbol| symbol.item_range)
            .collect::<std::collections::BTreeSet<_>>();
        invalid.retain(|range| declared.contains(range));
    }

    fn retained_bytes(&self) -> usize {
        self.0
            .get()
            .and_then(|(_, invalid)| invalid.as_ref())
            .map_or(0, |invalid| {
                invalid
                    .len()
                    .saturating_mul(std::mem::size_of::<ByteRange>())
            })
    }
}

impl PartialEq for SyntaxFacts {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            origin,
            language,
            shipped_language: _,
            syntax_elements: _,
            places,
            symbols,
            left_out_symbols,
            export_bindings,
            macro_invocations,
            scope,
            static_facts,
            has_errors,
            variance_errors_only,
            left_out_declarations,
            markdown_facts,
            source_identity,
            syntax_limits,
            invalid_declarations: _,
            macro_invocation_ranges: _,
            inner_attribute_ranges: _,
            kept_body_edit: _,
        } = self;
        *origin == other.origin
            && *language == other.language
            && *places == other.places
            && *symbols == other.symbols
            && *left_out_symbols == other.left_out_symbols
            && *export_bindings == other.export_bindings
            && *macro_invocations == other.macro_invocations
            && *scope == other.scope
            && *static_facts == other.static_facts
            && *has_errors == other.has_errors
            && *variance_errors_only == other.variance_errors_only
            && *left_out_declarations == other.left_out_declarations
            && *markdown_facts == other.markdown_facts
            && *source_identity == other.source_identity
            && *syntax_limits == other.syntax_limits
    }
}

/// Immutable syntax facts for one source file and its project path.
///
/// Cloning a document or placing its facts at another path shares its syntax facts.
/// Equality compares the path, the facts, and the syntax element tables.
#[derive(Debug, Clone)]
pub struct SyntaxDocument {
    path: ProjectPath,
    facts: Arc<SyntaxFacts>,
}

impl PartialEq for SyntaxDocument {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
            && self.facts == other.facts
            && self.syntax_elements() == other.syntax_elements()
    }
}

/// Move the rows out of the growable buffer. Shrinking it in place can keep
/// the pages for the spare slots for the lifetime of the index.
pub(crate) fn fit_rows<T>(rows: &mut Vec<T>) {
    if rows.capacity() > rows.len() {
        let mut held = Vec::with_capacity(rows.len());
        held.append(rows);
        *rows = held;
    }
}

/// Numbers the declarations of every qualified name from 0, in source order.
///
/// Several declarations spelling one qualified name are one logical symbol; the ordinal
/// tells them apart without changing the name. Every provider funnels through
/// [`SyntaxDocument::new`], so the rule holds for every language, and a document
/// assembled again from numbered declarations numbers them the same way.
///
/// One pass with one map lookup per declaration: the provider's syntax element bound already
/// fixed how many declarations reach here, and no count passes the slice's length.
fn number_declarations(symbols: &mut [SyntaxSymbol]) {
    let mut counts: HashMap<&str, usize> = HashMap::with_capacity(symbols.len());
    let mut ordinals = Vec::with_capacity(symbols.len());
    for symbol in symbols.iter() {
        let count = counts.entry(symbol.qualified_name.as_str()).or_default();
        ordinals.push(*count);
        *count += 1;
    }
    for (symbol, ordinal) in symbols.iter_mut().zip(ordinals) {
        symbol.declaration_ordinal = ordinal;
    }
}

/// Keeps Contribution-admitted declarations in `symbols` and returns the other declarations
/// whose names a record may retain, with the count of every declaration left out.
///
/// A declaration whose name no record may retain, such as a quoted member name with a control
/// character, is counted alone. The provider's source and syntax element bounds apply to both
/// collections.
fn leave_out_refused_names(symbols: &mut Vec<SyntaxSymbol>) -> (Vec<SyntaxSymbol>, usize) {
    let retained = |name: &str| symbol_name_is_retained(name, usize::MAX);
    let mut left_out = Vec::new();
    let mut count = 0;
    let extracted = std::mem::take(symbols);
    symbols.reserve_exact(extracted.len());
    for symbol in extracted {
        if is_portable_name(&symbol.name) && is_portable_name(&symbol.qualified_name) {
            symbols.push(symbol);
            continue;
        }
        count += 1;
        if retained(&symbol.name) && retained(&symbol.qualified_name) {
            left_out.push(symbol);
        }
    }
    (left_out, count)
}

impl SyntaxDocument {
    /// Creates a file holder with no declaration syntax facts.
    ///
    /// Use this for selected text whose format has no shipped syntax provider. Format
    /// extraction remains the documentation adapter's responsibility.
    #[must_use]
    pub fn empty(language: Language, path: ProjectPath) -> Self {
        Self::new(language, path, Vec::new(), Vec::new(), false)
    }

    /// Assembles one document from a provider's extracted facts, numbering the
    /// declarations of every qualified name in source order. Declarations with
    /// nonportable names retain their complete syntax facts in the omitted collection.
    pub(crate) fn new(
        language: Language,
        path: ProjectPath,
        syntax_elements: Vec<SyntaxElement>,
        symbols: Vec<SyntaxSymbol>,
        has_errors: bool,
    ) -> Self {
        Self::assemble(language, path, syntax_elements, symbols, has_errors, None)
    }

    /// Checks literal Rust function header tokens within the token and source byte bounds.
    ///
    /// The tokens must come from the caller's checked original source range.
    #[must_use]
    pub fn function_header(input: &[&str], bounds: (usize, usize)) -> bool {
        let (tokens_max, source_bytes_max) = bounds;
        input.len() <= tokens_max
            && input
                .iter()
                .try_fold(0_usize, |bytes, token| bytes.checked_add(token.len()))
                .is_some_and(|bytes| bytes <= source_bytes_max)
            && rust_macros::function_header_tokens(input)
    }

    pub(crate) fn new_rust(
        language: Language,
        source: crate::SyntaxSource<'_>,
        limits: crate::SyntaxLimits,
        syntax_elements: Vec<SyntaxElement>,
        mut symbols: Vec<SyntaxSymbol>,
        has_errors: bool,
    ) -> Self {
        let mut invocations = Self::invocations(&language, &syntax_elements);
        if let Some(invocations) = &mut invocations {
            rust_macros::capture(
                source.text,
                &syntax_elements,
                invocations,
                Some((&language, limits, &mut symbols)),
            );
        }
        symbols.sort_by_key(|symbol| symbol.item_range.start);
        let mut document = Self::assemble(
            language,
            source.path.clone(),
            syntax_elements,
            symbols,
            has_errors,
            invocations,
        );
        let facts = Arc::make_mut(&mut document.facts);
        facts.source_identity = source.identity.cloned();
        facts.scope = rust_macros::capture_scope(
            source.text,
            facts.syntax_elements.as_deref().unwrap_or_default(),
        );
        facts.syntax_limits = Some(limits);
        document
    }

    fn invocations(
        language: &Language,
        syntax_elements: &[SyntaxElement],
    ) -> Option<Vec<MacroInvocation>> {
        (ShippedLanguage::of(language) == Some(ShippedLanguage::Rust)).then(|| {
            syntax_elements
                .iter()
                .filter(|syntax_element| {
                    RustGrammarSyntaxKind::MacroInvocation.matches(syntax_element.kind)
                        && syntax_element
                            .parent
                            .and_then(|parent| syntax_elements.get(parent))
                            .is_some_and(|parent| {
                                (RustGrammarSyntaxKind::SourceFile.matches(parent.kind)
                                    && parent.parent.is_none())
                                    || (RustGrammarSyntaxKind::ExpressionStatement
                                        .matches(parent.kind)
                                        && parent
                                            .parent
                                            .and_then(|root| syntax_elements.get(root))
                                            .is_some_and(|root| {
                                                RustGrammarSyntaxKind::SourceFile.matches(root.kind)
                                                    && root.parent.is_none()
                                            }))
                            })
                })
                .map(|syntax_element| (syntax_element.range, Vec::new(), None))
                .collect()
        })
    }

    fn assemble(
        language: Language,
        path: ProjectPath,
        syntax_elements: Vec<SyntaxElement>,
        mut symbols: Vec<SyntaxSymbol>,
        has_errors: bool,
        captured: Option<Vec<MacroInvocation>>,
    ) -> Self {
        number_declarations(&mut symbols);
        let declaration_syntax_elements =
            declaration_syntax_element_kinds(&syntax_elements, &symbols);
        for symbol in &mut symbols {
            if symbol.syntax_element_kind.is_none() {
                symbol.syntax_element_kind =
                    declaration_syntax_elements.get(&symbol.range).copied();
            }
        }
        let macro_invocations = captured.or_else(|| Self::invocations(&language, &syntax_elements));
        share_attributes(&mut symbols);
        let (left_out_symbols, left_out_declarations) = leave_out_refused_names(&mut symbols);
        Self {
            path,
            facts: Arc::new(SyntaxFacts {
                origin: SyntaxOrigin::Provider,
                shipped_language: crate::ShippedLanguage::of(&language),
                language,
                places: SyntaxPlaces::default(),
                syntax_elements: Some(Arc::from(syntax_elements)),
                symbols,
                left_out_symbols,
                export_bindings: None,
                macro_invocations,
                scope: None,
                static_facts: None,
                has_errors,
                variance_errors_only: false,
                left_out_declarations,
                markdown_facts: None,
                source_identity: None,
                syntax_limits: None,
                invalid_declarations: InvalidDeclarations::default(),
                macro_invocation_ranges: MacroInvocationRanges::default(),
                inner_attribute_ranges: InnerAttributeRanges::default(),
                kept_body_edit: KeptBodyEdit::default(),
            }),
        }
    }

    /// Keeps project declarations and the complete syntax tree without package-only bindings.
    #[must_use]
    pub fn without_package_bindings(mut self) -> Self {
        if self
            .facts
            .symbols
            .iter()
            .any(SyntaxSymbol::is_package_binding)
        {
            let facts = Arc::make_mut(&mut self.facts);
            facts.symbols.retain(|symbol| !symbol.is_package_binding());
            fit_rows(&mut facts.symbols);
            facts.invalid_declarations.narrow(&facts.symbols);
        }
        self
    }

    /// Places these facts at another project path.
    ///
    /// The caller must establish that source bytes, language, dialect, syntax bounds
    /// and [path mode](crate::syntax_cache_path_mode) match the facts this document holds.
    #[must_use]
    pub fn at_path(&self, path: ProjectPath) -> Self {
        Self {
            path,
            facts: Arc::clone(&self.facts),
        }
    }

    /// Keeps the provider's checked variance coverage separate from raw parser errors.
    pub(crate) fn with_variance_errors_only(mut self, proven: bool) -> Self {
        if proven {
            Arc::make_mut(&mut self.facts).variance_errors_only = true;
        }
        self
    }

    /// Attaches facts extracted from the same Markdown tree.
    pub(crate) fn with_markdown_facts(mut self, facts: MarkdownFacts) -> Self {
        let shared = Arc::make_mut(&mut self.facts);
        shared.has_errors |= !facts.error_ranges().is_empty();
        shared.markdown_facts = Some(facts);
        self
    }

    /// Attaches export bindings extracted from the same syntax tree.
    pub(crate) fn with_export_bindings(mut self, bindings: Vec<SyntaxExportBinding>) -> Self {
        Arc::make_mut(&mut self.facts).export_bindings = Some(bindings);
        self
    }

    pub(crate) fn with_static_facts(mut self, facts: Option<crate::StaticFacts>) -> Self {
        Arc::make_mut(&mut self.facts).static_facts = facts;
        self
    }

    /// Keeps the Rust macro invocation ranges the parse that built these facts answered, so
    /// [`SyntaxFacts::rust_macro_invocation_ranges`] reads them without parsing again.
    ///
    /// `ranges` is the answer under no bound; `None` is a refusal.
    pub(crate) fn with_rust_macro_invocation_ranges(
        mut self,
        ranges: Option<Arc<[ByteRange]>>,
    ) -> Self {
        Arc::make_mut(&mut self.facts).macro_invocation_ranges =
            MacroInvocationRanges(std::sync::OnceLock::from((usize::MAX, ranges)));
        self
    }

    /// Keeps the inner attribute ranges of the parse that built these facts, so
    /// [`SyntaxFacts::rust_inner_attribute_ranges`] reads them without parsing again.
    pub(crate) fn with_rust_inner_attribute_ranges(
        mut self,
        ranges: Option<Box<[ByteRange]>>,
    ) -> Self {
        Arc::make_mut(&mut self.facts).inner_attribute_ranges =
            InnerAttributeRanges(std::sync::OnceLock::from(ranges));
        self
    }

    /// Keeps which declarations the errors below `root` invalidate, so
    /// [`SyntaxFacts::invalid_declarations`] answers under `limits` without parsing again.
    ///
    /// `root` is the tree of the whole `source` these facts were read from. Call this last:
    /// the answer covers the declarations the document holds now. Facts without an error keep
    /// nothing.
    pub(crate) fn with_invalid_declarations(
        mut self,
        root: tree_sitter::Node<'_>,
        source: crate::SyntaxSource<'_>,
        limits: crate::SyntaxLimits,
    ) -> Self {
        if !self.facts.has_errors {
            return self;
        }
        let ranges = self.facts.item_ranges();
        let invalid = crate::parse_errors::invalid_declarations_in(
            root,
            &self.facts.language,
            source,
            limits,
            &ranges,
        )
        .ok();
        Arc::make_mut(&mut self.facts).invalid_declarations =
            InvalidDeclarations(std::sync::OnceLock::from((limits, invalid)));
        self
    }

    /// Returns the language identity these facts are filed under.
    #[must_use]
    pub fn language(&self) -> &Language {
        self.facts.language()
    }

    /// Returns source path.
    #[must_use]
    pub const fn path(&self) -> &ProjectPath {
        &self.path
    }

    /// Returns path-independent syntax facts.
    #[must_use]
    pub fn facts(&self) -> &SyntaxFacts {
        &self.facts
    }

    /// Bytes held by the document's syntax rows and declarations.
    #[must_use]
    pub fn row_bytes(&self) -> usize {
        get_size2::GetSize::get_size(self.facts())
    }

    /// Returns the identity key of the source these facts were parsed from.
    #[must_use]
    pub fn source_identity(&self) -> Option<&FileKey> {
        self.facts.source_identity()
    }

    pub(crate) fn with_source_witness(mut self, source: crate::SyntaxSource<'_>) -> Self {
        let facts = Arc::make_mut(&mut self.facts);
        facts.source_identity = source.identity.cloned();
        let source = source.text;
        let syntax_elements = facts.syntax_elements.clone().unwrap_or_default();
        if ShippedLanguage::of(&facts.language) == Some(ShippedLanguage::Rust) {
            facts.scope = rust_macros::capture_scope(source, &syntax_elements);
        }
        if let Some(invocations) = &mut facts.macro_invocations {
            rust_macros::capture(source, &syntax_elements, invocations, None);
        }
        self
    }

    /// Returns every named syntax element in pre-order.
    #[must_use]
    pub fn syntax_elements(&self) -> &[SyntaxElement] {
        self.facts.syntax_elements().unwrap_or_default()
    }

    /// Returns extracted declarations in source order.
    #[must_use]
    pub fn symbols(&self) -> &[SyntaxSymbol] {
        self.facts.symbols()
    }

    /// How many extracted declarations this document leaves out: each with
    /// a `name` or `qualified_name` the Contribution contract refuses -
    /// empty or holding a control character.
    #[must_use]
    pub fn left_out_declaration_count(&self) -> usize {
        self.facts.left_out_declaration_count()
    }

    /// Reports whether parser observed malformed syntax.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.facts.has_errors()
    }

    /// Returns Markdown block and inline facts when the Markdown provider produced them.
    #[must_use]
    pub fn markdown_facts(&self) -> Option<&MarkdownFacts> {
        self.facts.markdown_facts()
    }

    /// Returns syntax elements covering byte position, outermost first.
    #[must_use]
    pub fn syntax_elements_at(&self, position: u64) -> Vec<&SyntaxElement> {
        self.syntax_elements()
            .iter()
            .filter(|syntax_element| syntax_element.range.contains(position))
            .collect()
    }

    /// Returns the innermost syntax element at `range`: the one spanning it exactly, or under
    /// [`SyntaxMatch::Enclosing`] the one whose span contains it. `None` when no syntax element matches.
    ///
    /// Pre-order lists every syntax element after its ancestors, so the last match is the innermost.
    #[must_use]
    pub fn syntax_element_at(
        &self,
        range: ByteRange,
        matching: SyntaxMatch,
    ) -> Option<&SyntaxElement> {
        self.syntax_elements()
            .iter()
            .rev()
            .find(|syntax_element| match matching {
                SyntaxMatch::Exact => syntax_element.range == range,
                SyntaxMatch::Enclosing => syntax_element.range.encloses(range),
            })
    }

    /// Clones the shared path-independent facts.
    #[must_use]
    pub fn shared_facts(&self) -> Arc<SyntaxFacts> {
        Arc::clone(&self.facts)
    }

    /// Captures the package declaration positions before releasing syntax elements.
    #[must_use]
    pub fn into_package_facts(self) -> Arc<SyntaxFacts> {
        self.facts.into_package_facts()
    }

    /// Returns shared path-independent facts with the complete syntax element table released.
    ///
    /// An owner that keeps facts for long, such as an index, holds no syntax element rows: a read that
    /// needs them parses the captured bytes again under the same bounds.
    #[must_use]
    pub fn into_facts(self) -> Arc<SyntaxFacts> {
        self.facts.release_elements()
    }
}

impl SyntaxFacts {
    /// Retains positions when a supplier passes a live parse to package analysis.
    #[must_use]
    pub fn into_package_facts(mut self: Arc<Self>) -> Arc<Self> {
        if let Some(elements) = self.syntax_elements() {
            let places = SyntaxPlaces::capture(elements, self.symbols());
            Arc::make_mut(&mut self).places = places;
        }
        self.release_elements()
    }

    fn release_elements(mut self: Arc<Self>) -> Arc<Self> {
        if self.syntax_elements.is_some() {
            let facts = Arc::make_mut(&mut self);
            facts.syntax_elements = None;
            fit_rows(&mut facts.symbols);
            fit_rows(&mut facts.left_out_symbols);
            if let Some(static_facts) = &mut facts.static_facts {
                static_facts.fit_rows();
            }
        }
        self
    }

    /// Binds the whole component to its indexed path, including when a content
    /// cache supplies the same parse under a different file name.
    #[must_use]
    pub fn at_component_path(mut self: Arc<Self>, path: &ProjectPath, text: &str) -> Arc<Self> {
        if !matches!(
            self.shipped_language,
            Some(ShippedLanguage::Vue | ShippedLanguage::Svelte)
        ) {
            return self;
        }
        let name = path.as_str();
        if let Some(first) = self.symbols.first()
            && first.kinds.contains(&SymbolKind::Module)
        {
            if first.name != name {
                let component = &mut Arc::make_mut(&mut self).symbols[0];
                name.clone_into(&mut component.name);
                name.clone_into(&mut component.qualified_name);
            }
            return self;
        }
        let range = ByteRange {
            start: 0,
            end: text.len() as u64,
        };
        let component = SyntaxSymbol {
            name: name.to_owned(),
            qualified_name: name.to_owned(),
            declaration_ordinal: 0,
            container: None,
            range,
            item_range: range,
            name_range: None,
            body_range: Some(range),
            attributes: Arc::new(SyntaxAttributes {
                kind: crate::web_component::MODULE,
                syntax_element_kind: None,
                kinds: vec![SymbolKind::Module],
                visibility: None,
                signatures: Arc::from([]),
                documentation: Arc::from([]),
                documentation_ranges: Vec::new(),
                module_path: None,
                python_overload: None,
                rust_structural_impl: false,
                ecmascript_implicit_export: false,
            }),
        };
        Arc::make_mut(&mut self).symbols.insert(0, component);
        self
    }

    /// Adds the source-file declaration of a library established by its Cargo manifest.
    ///
    /// The caller supplies the selected crate name. The retained Rust facts must carry the
    /// source's identity and hold no omitted declaration. The manifest identifies the
    /// root even when an item in the file has a parse error.
    #[must_use]
    pub fn with_rust_library_root(
        mut self,
        name: &str,
        source: crate::SyntaxSource<'_>,
    ) -> Option<Self> {
        let root = self.rust_source_module(name, source, crate::RustSourceModule::LibraryRoot)?;
        let mut root = root;
        let mut offset = 0_u64;
        let mut lines = Vec::new();
        for line in source.text.split_inclusive('\n') {
            let text = line.trim_end_matches(['\r', '\n']);
            let trimmed = text.trim_start();
            if let Some(comment) = trimmed.strip_prefix("//!") {
                lines.push(comment.strip_prefix(' ').unwrap_or(comment));
                root.documentation_ranges.push(ByteRange {
                    start: offset + u64::try_from(text.len() - trimmed.len()).ok()?,
                    end: offset + u64::try_from(text.len()).ok()?,
                });
            } else if !trimmed.is_empty()
                && !trimmed.starts_with("//")
                && !trimmed.starts_with("#![")
            {
                break;
            }
            offset += u64::try_from(line.len()).ok()?;
        }
        if !lines.is_empty() {
            root.documentation = Arc::from([Documentation {
                format: rift_protocol::read::DocumentationFormat::Markdown,
                text: lines.join("\n"),
            }]);
        }
        self.symbols.insert(0, root);
        Some(self)
    }

    /// Adds checked authored Rust macro items after other syntax declarations.
    ///
    /// The caller establishes the selected macro and the admitted declaration owner.
    #[must_use]
    pub fn with_rust_macro_items(mut self, methods: Vec<SyntaxSymbol>) -> Self {
        self.symbols.extend(methods);
        self.symbols.sort_by_key(|symbol| symbol.item_range.start);
        number_declarations(&mut self.symbols);
        self
    }

    /// Captures a separate whole-file declaration for an out-of-line Rust module.
    /// The caller establishes the authored module path and package owner.
    #[must_use]
    pub fn rust_module_source(
        &self,
        name: &str,
        source: crate::SyntaxSource<'_>,
    ) -> Option<Arc<Self>> {
        let symbol =
            self.rust_source_module(name, source, crate::RustSourceModule::ModuleSource)?;
        let mut facts =
            SyntaxDocument::empty(self.language.clone(), source.path.clone()).into_facts();
        Arc::get_mut(&mut facts)?.symbols.push(symbol);
        Some(facts)
    }

    fn rust_source_module(
        &self,
        name: &str,
        source: crate::SyntaxSource<'_>,
        qualified: crate::RustSourceModule,
    ) -> Option<SyntaxSymbol> {
        if ShippedLanguage::of(&self.language) != Some(ShippedLanguage::Rust)
            || self.left_out_declaration_count() != 0
            || !self.parsed_from(source)
            || !is_portable_name(name)
        {
            return None;
        }
        let source = source.text;
        let range = ByteRange {
            start: 0,
            end: u64::try_from(source.len()).ok()?,
        };
        Some(SyntaxSymbol {
            declaration_ordinal: 0,
            qualified_name: qualified.as_str().to_owned(),
            container: None,
            name: name.to_owned(),
            range,
            item_range: range,
            name_range: None,
            body_range: Some(range),
            attributes: std::sync::Arc::new(crate::SyntaxAttributes {
                kind: RustSymbolKind::Module.as_str(),
                syntax_element_kind: Some(RustGrammarSyntaxKind::SourceFile.as_str()),
                kinds: vec![SymbolKind::Module],
                visibility: None,
                signatures: Arc::from([]),
                documentation: Arc::from([]),
                documentation_ranges: Vec::new(),
                module_path: None,
                python_overload: None,
                rust_structural_impl: false,
                ecmascript_implicit_export: false,
            }),
        })
    }

    /// Returns captured source-based name-resolution evidence, when recorded.
    #[must_use]
    pub const fn static_facts(&self) -> Option<&crate::StaticFacts> {
        self.static_facts.as_ref()
    }

    /// Returns the complete named tree in pre-order, or `None` when these facts hold none.
    #[must_use]
    pub fn syntax_elements(&self) -> Option<&[SyntaxElement]> {
        self.syntax_elements.as_deref()
    }

    /// Returns recorded export bindings, or `None` for unrecorded facts.
    #[must_use]
    pub fn export_bindings(&self) -> Option<&[SyntaxExportBinding]> {
        self.export_bindings.as_deref()
    }

    /// Returns original Rust scopes, or `None` for unrecorded scope facts.
    #[must_use]
    pub fn scope(&self) -> Option<&[Scope]> {
        self.scope.as_deref()
    }

    /// Returns captured top-level Rust macro invocations, or `None` for unrecorded facts.
    #[must_use]
    pub fn macro_invocations(&self) -> Option<&[MacroInvocation]> {
        self.macro_invocations.as_deref()
    }
    /// Returns whether these facts came from a provider or framework context.
    #[must_use]
    pub const fn origin(&self) -> SyntaxOrigin {
        self.origin
    }

    /// Returns the language identity these facts are filed under.
    #[must_use]
    pub fn language(&self) -> &Language {
        &self.language
    }

    /// Returns the closed language and dialect this build serves for these facts.
    #[must_use]
    pub const fn shipped_language(&self) -> Option<crate::ShippedLanguage> {
        self.shipped_language
    }

    /// Returns the identity key of the source these facts were parsed from.
    #[must_use]
    pub const fn source_identity(&self) -> Option<&FileKey> {
        self.source_identity.as_ref()
    }

    /// Whether these facts were parsed from `source`: both carry the same identity key.
    #[must_use]
    pub fn parsed_from(&self, source: crate::SyntaxSource<'_>) -> bool {
        self.source_identity.is_some() && self.source_identity.as_ref() == source.identity
    }

    /// Returns extracted declarations in source order.
    #[must_use]
    pub fn symbols(&self) -> &[SyntaxSymbol] {
        &self.symbols
    }

    /// Qualified names of TypeScript methods that can own a value parameter.
    #[must_use]
    pub fn typescript_method_names(&self) -> BTreeSet<&str> {
        if !ShippedLanguage::of(&self.language).is_some_and(ShippedLanguage::is_typescript)
            || !self
                .symbols
                .iter()
                .any(SyntaxSymbol::is_ecmascript_parameter)
        {
            return BTreeSet::new();
        }
        self.symbols
            .iter()
            .filter(|symbol| symbol.kind == "method")
            .map(|symbol| symbol.qualified_name.as_str())
            .collect()
    }

    /// Number of established declaration candidates before optional package bindings.
    #[must_use]
    pub fn primary_symbols_len(&self) -> usize {
        if matches!(
            ShippedLanguage::of(&self.language),
            Some(
                ShippedLanguage::Rust
                    | ShippedLanguage::Python
                    | ShippedLanguage::JavaScript
                    | ShippedLanguage::TypeScript
                    | ShippedLanguage::TypeScriptTsx
            )
        ) {
            self.symbols
                .iter()
                .filter(|symbol| !symbol.is_package_binding())
                .count()
        } else {
            self.symbols.len()
        }
    }

    /// Full declarations omitted from the portable Contribution collection.
    #[must_use]
    pub fn left_out_symbols(&self) -> &[SyntaxSymbol] {
        &self.left_out_symbols
    }

    /// How many extracted declarations this document leaves out.
    #[must_use]
    pub const fn left_out_declaration_count(&self) -> usize {
        self.left_out_declarations
    }

    /// Reports whether parser observed malformed syntax.
    #[must_use]
    pub const fn has_errors(&self) -> bool {
        self.has_errors
    }

    fn item_ranges(&self) -> Vec<ByteRange> {
        self.symbols
            .iter()
            .map(|symbol| symbol.item_range)
            .collect()
    }

    /// Item ranges of these facts' declarations that contain a parser error or sit inside an
    /// error subtree, as [`crate::SyntaxProvider::invalid_declarations`] answers them.
    ///
    /// `source` must be the bytes these facts were parsed from. Facts an analysis under
    /// `limits` built from a source with an error already hold the answer. Other facts parse
    /// `source` again on the first call; later calls under the same limits reuse that answer,
    /// so a pass that runs on every index build validates a held file once. `None` is a
    /// refusal: no provider for the language or a crossed syntax bound.
    #[must_use]
    pub fn invalid_declarations(
        &self,
        source: crate::SyntaxSource<'_>,
        limits: crate::SyntaxLimits,
    ) -> Option<std::collections::BTreeSet<ByteRange>> {
        let validate = || {
            crate::registry::provider_for_language(&self.language)?
                .invalid_declarations(source, limits, &self.item_ranges())
                .ok()
        };
        let (validated, invalid) = self
            .invalid_declarations
            .0
            .get_or_init(|| (limits, validate()));
        if *validated == limits {
            invalid.clone()
        } else {
            validate()
        }
    }

    /// Returns the range of every Rust macro invocation in `source`, nested ones included,
    /// in source order.
    ///
    /// `source` must be the bytes these facts were parsed from. Facts built by a Rust parse
    /// already hold the answer; other facts parse `source` again on the first call and keep
    /// that answer, so a pass that runs on every index build reads a held file once. A kept
    /// list answers every bound; a kept refusal answers every bound up to its own. `None` is a
    /// refusal: a zero bound, a source over the source bound, a cancelled parse, or more than
    /// `ranges_max` invocations.
    #[must_use]
    pub fn rust_macro_invocation_ranges(
        &self,
        source: &str,
        ranges_max: usize,
    ) -> Option<Arc<[ByteRange]>> {
        let capture = || crate::rust::macro_invocation_ranges(source, None, ranges_max);
        let (captured, ranges) = self
            .macro_invocation_ranges
            .0
            .get_or_init(|| (ranges_max, capture()));
        match ranges {
            // A kept list holds every invocation, so the bound applies as a capture under it refuses.
            Some(ranges) => {
                (ranges_max != 0 && ranges.len() <= ranges_max).then(|| Arc::clone(ranges))
            }
            // A refusal under one bound holds under every smaller bound.
            None if ranges_max <= *captured => None,
            None => capture(),
        }
    }

    /// Returns the ranges of the inner attributes a Rust `source` writes for its own module,
    /// in source order. Those inside an item are not among them.
    ///
    /// `source` must be the bytes these facts were parsed from. Facts built by a Rust parse
    /// already hold the answer; other facts parse `source` again on the first call and keep
    /// that answer. `None` is a refusal: a source over the source bound or a cancelled parse.
    #[must_use]
    pub fn rust_inner_attribute_ranges(&self, source: &str) -> Option<&[ByteRange]> {
        self.inner_attribute_ranges
            .0
            .get_or_init(|| crate::rust::inner_attribute_ranges(source, None))
            .as_deref()
    }

    /// Whether the provider explained every parser error by a checked TypeScript variance
    /// annotation.
    #[must_use]
    pub const fn variance_errors_only(&self) -> bool {
        self.variance_errors_only
    }

    /// Whether the provider parsed the declaration inventory or explained each parser error
    /// by a checked TypeScript variance annotation.
    #[must_use]
    pub const fn declaration_syntax_complete(&self) -> bool {
        !self.has_errors || self.variance_errors_only
    }

    /// Returns Markdown block and inline facts when the Markdown provider produced them.
    #[must_use]
    pub const fn markdown_facts(&self) -> Option<&MarkdownFacts> {
        self.markdown_facts.as_ref()
    }
}

fn declaration_syntax_element_kinds(
    syntax_elements: &[SyntaxElement],
    symbols: &[SyntaxSymbol],
) -> BTreeMap<ByteRange, &'static str> {
    let mut ranges = symbols
        .iter()
        .map(|symbol| symbol.range)
        .collect::<HashSet<_>>();
    let mut declaration_syntax_elements = BTreeMap::new();
    for syntax_element in syntax_elements {
        if ranges.remove(&syntax_element.range) {
            declaration_syntax_elements.insert(syntax_element.range, syntax_element.kind);
        }
    }
    declaration_syntax_elements
}

impl SyntaxDocument {
    pub(crate) fn with_framework_context(mut self) -> Self {
        Arc::make_mut(&mut self.facts).origin = SyntaxOrigin::Framework;
        self
    }

    /// Adds declarations omitted by documents merged into this document.
    pub(crate) fn with_left_out_declarations(mut self, count: usize) -> Self {
        let facts = Arc::make_mut(&mut self.facts);
        facts.left_out_declarations = facts
            .left_out_declarations
            .checked_add(count)
            .expect("merged omitted declaration count must fit usize");
        self
    }

    pub(crate) fn with_syntax_limits(mut self, limits: crate::SyntaxLimits) -> Self {
        Arc::make_mut(&mut self.facts).syntax_limits = Some(limits);
        self
    }
}

impl SyntaxFacts {
    /// Returns the effective syntax bounds recorded by the provider.
    #[must_use]
    pub const fn syntax_limits(&self) -> Option<crate::SyntaxLimits> {
        self.syntax_limits
    }

    pub(crate) fn restored(
        mut parts: crate::SyntaxFactsParts,
        limits: crate::SyntaxLimits,
    ) -> Self {
        share_attributes(&mut parts.symbols);
        share_attributes(&mut parts.left_out_symbols);
        Self {
            origin: parts.origin,
            shipped_language: crate::ShippedLanguage::of(&parts.language),
            language: parts.language,
            syntax_elements: None,
            places: parts.places,
            symbols: parts.symbols,
            left_out_symbols: parts.left_out_symbols,
            export_bindings: parts.export_bindings,
            macro_invocations: parts.macro_invocations,
            scope: parts.scope,
            static_facts: parts.static_facts,
            has_errors: parts.has_errors,
            variance_errors_only: parts.variance_errors_only,
            left_out_declarations: parts.left_out_declarations,
            markdown_facts: parts.markdown_facts,
            source_identity: Some(parts.source_identity),
            syntax_limits: Some(limits),
            invalid_declarations: InvalidDeclarations::default(),
            macro_invocation_ranges: MacroInvocationRanges::default(),
            inner_attribute_ranges: InnerAttributeRanges::default(),
            kept_body_edit: KeptBodyEdit::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use rift_core::declaration_address;

    use super::*;
    use crate::contribution::DocumentPlacement;
    use crate::provider::{SyntaxLimits, SyntaxProvider, SyntaxSource};

    fn language() -> Language {
        Language {
            name: "yaml".to_owned(),
            dialect: None,
        }
    }

    fn path() -> ProjectPath {
        ProjectPath::new(".github/dependabot.yml").expect("valid fixture path")
    }

    fn rust_document(path: &ProjectPath, source: &str) -> SyntaxDocument {
        rust_document_with_limits(path, source, SyntaxLimits::default())
    }

    fn rust_document_with_limits(
        path: &ProjectPath,
        source: &str,
        limits: SyntaxLimits,
    ) -> SyntaxDocument {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::rust_document").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        crate::registry::provider_for_extension("rs")
            .expect("the Rust provider claims rs")
            .analyze(
                SyntaxSource {
                    path,
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                limits,
            )
            .expect("the Rust fixture parses")
    }

    /// One declaration spelling `qualified_name`, spanning one byte at
    /// `start` so source order stays readable in an assertion.
    fn symbol(qualified_name: &str, start: u64) -> SyntaxSymbol {
        let range = ByteRange {
            start,
            end: start + 1,
        };
        SyntaxSymbol {
            name: qualified_name.to_owned(),
            qualified_name: qualified_name.to_owned(),
            declaration_ordinal: 0,
            container: None,
            range,
            item_range: range,
            name_range: None,
            body_range: None,
            attributes: std::sync::Arc::new(crate::SyntaxAttributes {
                kind: "mapping_entry",
                syntax_element_kind: None,
                kinds: Vec::new(),
                visibility: None,
                signatures: Arc::from([]),
                documentation: Arc::from([]),
                documentation_ranges: Vec::new(),
                module_path: None,
                python_overload: None,
                rust_structural_impl: false,
                ecmascript_implicit_export: false,
            }),
        }
    }

    #[test]
    fn optional_overload_evidence_uses_one_word_per_declaration() {
        let row = symbol("entry", 0);
        assert_eq!(
            std::mem::size_of_val(&row.python_overload),
            std::mem::size_of::<usize>()
        );
    }

    /// A document whose declarations spell `names` in source order.
    fn document(names: &[&str]) -> SyntaxDocument {
        let symbols = names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let start = u64::try_from(index).expect("fixture index fits a byte offset");
                symbol(name, start)
            })
            .collect();
        SyntaxDocument::new(language(), path(), Vec::new(), symbols, false)
    }

    #[test]
    fn empty_file_holder_keeps_language_and_path_without_declarations() {
        let language = language();
        let path = path();

        let document = SyntaxDocument::empty(language.clone(), path.clone());

        assert_eq!(document.language(), &language);
        assert_eq!(document.path(), &path);
        assert!(document.syntax_elements().is_empty());
        assert!(document.symbols().is_empty());
        assert!(!document.has_errors());
    }

    #[test]
    fn placing_same_facts_at_another_path_keeps_old_document_and_releases_on_drop() {
        let first_path = ProjectPath::new("src/first.rs").expect("valid first path");
        let second_path = ProjectPath::new("src/second.rs").expect("valid second path");
        let source = "pub fn beacon() {}\n";
        let first = rust_document(&first_path, source);
        let facts = Arc::downgrade(&first.facts);

        let second = first.at_path(second_path.clone());
        assert_eq!(first.path(), &first_path);
        assert_eq!(second.path(), &second_path);
        assert!(Arc::ptr_eq(&first.facts, &second.facts));
        assert_eq!(second.language(), first.language());
        assert_eq!(second.source_identity(), first.source_identity());
        assert_eq!(second.syntax_elements(), first.syntax_elements());
        assert_eq!(second.symbols(), first.symbols());
        assert_eq!(second.has_errors(), first.has_errors());
        assert_eq!(
            DocumentPlacement::project(&first)
                .expect("first project placement")
                .identity_path(),
            first_path.as_str()
        );
        assert_eq!(
            DocumentPlacement::project(&second)
                .expect("second project placement")
                .identity_path(),
            second_path.as_str()
        );

        let changed = rust_document(&second_path, "pub fn lantern() {}\n");
        assert_ne!(changed.symbols(), second.symbols());
        assert_eq!(second.symbols()[0].name, "beacon");

        drop(first);
        drop(second);
        assert!(facts.upgrade().is_none());
    }

    #[test]
    fn placing_facts_keeps_the_language_and_dialect_that_produced_them() {
        use crate::typescript::TypeScriptDialect;
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::placing_facts_keeps_the_language_and_dialect_that_produced_them"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let path = ProjectPath::new("src/view.tsx").expect("valid TypeScript path");
        let source = "const App = () => <section />;\n";
        let tsx = TypeScriptDialect::Tsx
            .provider()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("the TSX fixture parses");
        let typescript = TypeScriptDialect::TypeScript
            .provider()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("the TypeScript grammar records its parse result");

        let placed = tsx.at_path(ProjectPath::new("src/copied.ts").expect("valid copied path"));
        assert_eq!(placed.language().name, "typescript");
        assert_eq!(placed.language().dialect.as_deref(), Some("tsx"));
        assert_eq!(typescript.language().name, "typescript");
        assert_eq!(typescript.language().dialect, None);
        assert_ne!(placed.language(), typescript.language());
        assert_eq!(placed.syntax_elements(), tsx.syntax_elements());
        assert_eq!(placed.symbols(), tsx.symbols());
    }

    #[test]
    fn indexed_facts_release_syntax_element_table_and_keep_first_declaration_match() {
        let range = ByteRange { start: 7, end: 8 };
        let document = SyntaxDocument::new(
            language(),
            path(),
            vec![
                SyntaxElement {
                    kind: "first_kind",
                    range,
                    parent: None,
                    has_error: false,
                },
                SyntaxElement {
                    kind: "second_kind",
                    range,
                    parent: Some(0),
                    has_error: true,
                },
            ],
            vec![symbol("entry", range.start)],
            false,
        );
        let syntax_element_table = Arc::downgrade(
            document
                .facts
                .syntax_elements
                .as_ref()
                .expect("a parsed document holds its syntax element table"),
        );
        assert_eq!(
            document
                .syntax_elements()
                .iter()
                .find(|syntax_element| syntax_element.range == range)
                .map(|syntax_element| syntax_element.kind),
            Some("first_kind")
        );

        let parsed = document.facts().clone();
        let facts = document.into_facts();
        assert_eq!(
            *facts, parsed,
            "releasing the syntax element table keeps the facts equal"
        );
        assert!(
            parsed
                .syntax_elements()
                .is_some_and(|syntax_elements| syntax_elements.len() == 2)
        );
        assert_eq!(facts.syntax_elements(), None);
        let heap = |facts: &SyntaxFacts| {
            get_size2::GetSize::get_heap_size_with_tracker(
                facts,
                get_size2::StandardTracker::default(),
            )
            .0
        };
        let mut without_syntax_elements = parsed.clone();
        without_syntax_elements.syntax_elements = None;
        assert_eq!(
            heap(&parsed),
            heap(&without_syntax_elements) + 2 * std::mem::size_of::<SyntaxElement>(),
            "a held syntax element table counts toward the retained bytes"
        );
        drop(parsed);
        assert!(syntax_element_table.upgrade().is_none());
        assert_eq!(facts.symbols()[0].syntax_element_kind, Some("first_kind"));
    }

    /// A Rust document with a module nesting a function, beside a free function.
    const NESTED_SOURCE: &str = "/// Lamp.\npub mod lamp {\n    /// Light.\n    pub fn light() -> u8 {\n        1\n    }\n}\n\npub fn dim() {}\n";

    fn range_of(text: &str) -> ByteRange {
        let start = NESTED_SOURCE.find(text).expect("fixture text");
        ByteRange {
            start: start as u64,
            end: (start + text.len()) as u64,
        }
    }

    fn declared<'a>(document: &'a SyntaxDocument, name: &str) -> &'a SyntaxSymbol {
        document
            .symbols()
            .iter()
            .find(|symbol| symbol.name == name)
            .expect("fixture declaration")
    }

    #[test]
    fn documents_are_equal_when_path_facts_and_syntax_element_tables_agree() {
        let path = ProjectPath::new("src/lib.rs").expect("valid path");
        let document = rust_document(&path, NESTED_SOURCE);

        let moved = document.at_path(ProjectPath::new("src/moved.rs").expect("valid path"));
        let released = SyntaxDocument {
            path: path.clone(),
            facts: document.clone().into_facts(),
        };

        assert_eq!(document, rust_document(&path, NESTED_SOURCE));
        assert_ne!(document, moved, "the path differs");
        assert_ne!(document, released, "the syntax element table differs");
        assert_eq!(*document.facts(), *released.facts());
    }

    #[test]
    fn syntax_element_at_answers_the_innermost_exact_or_enclosing_syntax_element() {
        let path = ProjectPath::new("src/lib.rs").expect("valid path");
        let document = rust_document(&path, NESTED_SOURCE);
        let literal = range_of("1\n");
        let literal = ByteRange {
            end: literal.start + 1,
            ..literal
        };

        let exact = document
            .syntax_element_at(literal, SyntaxMatch::Exact)
            .expect("the literal syntax element");
        assert_eq!(exact.range, literal);
        assert_eq!(exact.kind, "integer_literal");
        let inside = ByteRange {
            start: literal.start,
            end: literal.start,
        };
        assert_eq!(document.syntax_element_at(inside, SyntaxMatch::Exact), None);
        assert_eq!(
            document
                .syntax_element_at(inside, SyntaxMatch::Enclosing)
                .map(|syntax_element| syntax_element.kind),
            Some("integer_literal")
        );
        let function = declared(&document, "light").item_range;
        let across = ByteRange {
            start: function.start,
            end: literal.end,
        };
        assert_eq!(
            document
                .syntax_element_at(across, SyntaxMatch::Enclosing)
                .map(|syntax_element| syntax_element.range),
            Some(function)
        );
        let past = ByteRange {
            start: 0,
            end: NESTED_SOURCE.len() as u64 + 1,
        };
        assert_eq!(
            document.syntax_element_at(past, SyntaxMatch::Enclosing),
            None
        );
    }

    #[test]
    fn a_released_syntax_element_table_answers_no_syntax_element() {
        let path = ProjectPath::new("src/lib.rs").expect("valid path");
        let document = rust_document(&path, NESTED_SOURCE);
        let released = SyntaxDocument {
            path: path.clone(),
            facts: document.into_facts(),
        };
        assert!(released.syntax_elements().is_empty());
        assert!(released.syntax_element_places(|_, _| true).is_empty());
        assert_eq!(
            released.syntax_element_at(ByteRange { start: 0, end: 1 }, SyntaxMatch::Enclosing),
            None
        );
    }

    /// Rust source with invocations at crate level, in blocks and closures, and inside
    /// inline modules nested in one another.
    const INVOCATIONS_SOURCE: &str = "outer! { inner!(); }\n\
        fn body() {\n    let value = vec![format!(\"{}\", 1)];\n    \
        if value.is_empty() { println!(\"{}\", line!()); }\n    \
        let check = || assert!(true);\n}\n\
        mod nested {\n    item!();\n    mod deeper {\n        \
        fn depth() -> u8 { first!(second!()) }\n    }\n}\n";

    #[test]
    fn parsed_rust_facts_hold_the_macro_invocation_ranges_of_their_parse() {
        let path = ProjectPath::new("src/lib.rs").expect("valid path");
        let document = rust_document(&path, INVOCATIONS_SOURCE);
        // The parse that built the facts already answered: no read parses again.
        let (bound, parsed) = document
            .facts()
            .macro_invocation_ranges
            .0
            .get()
            .cloned()
            .expect("a fresh parse keeps the invocation ranges");
        assert_eq!(bound, usize::MAX);
        let parsed = parsed.expect("the parse answers every invocation");
        let texts = parsed
            .iter()
            .map(|range| {
                let start = usize::try_from(range.start).expect("range start");
                let end = usize::try_from(range.end).expect("range end");
                &INVOCATIONS_SOURCE[start..end]
            })
            .collect::<Vec<_>>();
        assert!(texts.contains(&"assert!(true)"));
        assert!(texts.contains(&"item!()"));
        assert!(texts.contains(&"first!(second!())"));

        let max = SyntaxLimits::DEFAULT.syntax_elements_max();
        let kept = document
            .facts()
            .rust_macro_invocation_ranges("", max)
            .expect("kept ranges");
        assert!(Arc::ptr_eq(&kept, &parsed));

        // A copy starts empty and answers through the lazy parse: the answers agree.
        let copy = document.facts().clone();
        assert!(copy.macro_invocation_ranges.0.get().is_none());
        let lazy = copy
            .rust_macro_invocation_ranges(INVOCATIONS_SOURCE, max)
            .expect("lazy ranges");
        assert_eq!(lazy, parsed);
        let queried = crate::RustQuery::new("(macro_invocation) @invocation")
            .and_then(|query| query.captures(INVOCATIONS_SOURCE, max))
            .expect("query captures")
            .into_iter()
            .map(|capture| capture.range)
            .collect::<Vec<_>>();
        assert_eq!(parsed.as_ref(), queried.as_slice());

        // The bound applies at read, refusing as the lazy call refuses.
        let count = parsed.len();
        assert_eq!(
            document.facts().rust_macro_invocation_ranges("", count - 1),
            None
        );
        assert_eq!(
            document
                .facts()
                .rust_macro_invocation_ranges("", count)
                .as_deref(),
            Some(parsed.as_ref())
        );
        assert_eq!(document.facts().rust_macro_invocation_ranges("", 0), None);
        let fresh = document.facts().clone();
        assert_eq!(
            fresh.rust_macro_invocation_ranges(INVOCATIONS_SOURCE, count - 1),
            None
        );
    }

    #[test]
    fn custom_limits_keep_the_ranges_of_a_trait_with_empty_bounds() {
        const SOURCE: &str = "#![allow(dead_code)]\npub trait T: where Self: Sized { fn open(&self); }\nfn run() { open!(); }\n";
        let path = ProjectPath::new("src/lib.rs").expect("valid path");
        let limits = SyntaxLimits::new(SOURCE.len(), 256, 64).expect("positive limits");
        let document = rust_document_with_limits(&path, SOURCE, limits);
        assert!(!document.has_errors());
        let facts = document.facts();
        assert!(facts.macro_invocation_ranges.0.get().is_some());
        assert!(facts.inner_attribute_ranges.0.get().is_some());

        let copy = facts.clone();
        let calls = facts
            .rust_macro_invocation_ranges(SOURCE, 1)
            .expect("macro");
        assert_eq!(calls.len(), 1);
        assert_eq!(
            copy.rust_macro_invocation_ranges(SOURCE, 1).as_deref(),
            Some(calls.as_ref())
        );
        let attributes = facts
            .rust_inner_attribute_ranges(SOURCE)
            .expect("attribute");
        assert_eq!(attributes.len(), 1);
        assert_eq!(copy.rust_inner_attribute_ranges(SOURCE), Some(attributes));
    }

    #[test]
    fn parsed_rust_facts_hold_the_inner_attributes_of_their_module() {
        const SOURCE: &str = "#![allow(dead_code)]\n//! Text.\n#![cfg(test)]\n\
            mod nested { #![deny(warnings)] }\n#[inline]\nfn run() { #![allow(unused)] }\n";
        let path = ProjectPath::new("src/lib.rs").expect("valid path");
        let document = rust_document(&path, SOURCE);
        let texts = |ranges: &[ByteRange]| {
            ranges
                .iter()
                .map(|range| {
                    let start = usize::try_from(range.start).expect("range start");
                    let end = usize::try_from(range.end).expect("range end");
                    SOURCE[start..end].to_owned()
                })
                .collect::<Vec<_>>()
        };
        // The parse that built the facts already answered: no read parses again.
        let kept = document
            .facts()
            .rust_inner_attribute_ranges("")
            .expect("kept ranges");
        assert_eq!(texts(kept), ["#![allow(dead_code)]", "#![cfg(test)]"]);
        // A copy starts empty and answers through the lazy parse: the answers agree.
        let copy = document.facts().clone();
        assert!(copy.inner_attribute_ranges.0.get().is_none());
        assert_eq!(copy.rust_inner_attribute_ranges(SOURCE), Some(kept));
    }

    fn qualified_names(document: &SyntaxDocument) -> Vec<&str> {
        document
            .symbols()
            .iter()
            .map(|symbol| symbol.qualified_name.as_str())
            .collect()
    }

    #[test]
    fn test_a_document_without_repeated_names_keeps_every_qualified_name() {
        let document = document(&["version", "updates", "updates > directory"]);
        assert_eq!(
            qualified_names(&document),
            ["version", "updates", "updates > directory"]
        );
    }

    #[test]
    fn test_an_empty_symbol_list_stays_empty() {
        let document = document(&[]);
        assert!(document.symbols().is_empty());
    }

    #[test]
    fn declaration_slices_charge_their_reference_counts_once() {
        use get_size2::{GetSize, StandardTracker};
        let item = symbol("key", 0);
        let strings = item.name.capacity() + item.qualified_name.capacity();
        let pointers = 2 * size_of::<usize>();
        // One allocation for the attributes and one for each empty slice.
        let (bytes, seen) = item.get_heap_size_with_tracker(StandardTracker::new());
        assert_eq!(
            bytes,
            strings + size_of::<super::SyntaxAttributes>() + 3 * pointers
        );
        assert_eq!(item.get_heap_size_with_tracker(seen).0, strings);
    }

    #[test]
    fn different_declarations_share_empty_slices_in_one_file() {
        let mut rows = [symbol("one", 0), symbol("two", 1)];
        rows[1].visibility = Some("public".to_owned());
        super::share_attributes(&mut rows);
        assert_ne!(rows[0].visibility, rows[1].visibility);
        assert!(Arc::ptr_eq(&rows[0].signatures, &rows[1].signatures));
        assert!(Arc::ptr_eq(&rows[0].documentation, &rows[1].documentation));
    }

    #[test]
    fn declarations_share_repeated_attributes_but_keep_their_own_ranges() {
        let facts = document(&["key"; 1024]).into_facts();
        let symbols = facts.symbols();
        let bytes = rift_protocol::retained_vector_material(
            &facts.symbols,
            get_size2::StandardTracker::new(),
        )
        .0;
        assert!(
            bytes < 224 * symbols.len(),
            "{bytes} bytes for {} declarations",
            symbols.len()
        );
        let mut changed = symbols[0].clone();
        changed.visibility = Some("public".to_owned());
        assert_ne!(changed.visibility, symbols[0].visibility);
        for (ordinal, row) in symbols.iter().enumerate() {
            assert_eq!(row.declaration_ordinal, ordinal);
            assert_eq!(
                row.range.start,
                u64::try_from(ordinal).expect("ordinal fits")
            );
            assert!(row.visibility.is_none());
        }
    }

    #[test]
    fn published_symbols_keep_only_the_rows_in_use() {
        let facts = document(&["one", "two", "three", "four", "five"]).into_facts();
        assert_eq!(facts.symbols.len(), 5);
        assert_eq!(facts.symbols.capacity(), facts.symbols.len());
    }

    #[test]
    fn test_a_single_declaration_keeps_its_qualified_name() {
        let document = document(&["updates"]);
        assert_eq!(qualified_names(&document), ["updates"]);
    }

    /// The keys `(qualified_name, declaration_ordinal)` every declaration of `document`
    /// carries, in source order.
    fn keys(document: &SyntaxDocument) -> Vec<(&str, usize)> {
        document
            .symbols()
            .iter()
            .map(|symbol| (symbol.qualified_name.as_str(), symbol.declaration_ordinal))
            .collect()
    }

    /// Two declarations of one name both keep the name and take ordinals 0 and 1.
    #[test]
    fn test_two_declarations_under_one_name_keep_it_and_number_apart() {
        let document = document(&["port", "port"]);
        assert_eq!(keys(&document), [("port", 0), ("port", 1)]);
    }

    /// Two repeated names interleaved in one document number apart from each other, and a
    /// name one declaration spells keeps ordinal 0.
    #[test]
    fn test_interleaved_repeated_names_number_independently() {
        let document = document(&["version", "port", "host", "port", "host", "port"]);
        assert_eq!(
            keys(&document),
            [
                ("version", 0),
                ("port", 0),
                ("host", 0),
                ("port", 1),
                ("host", 1),
                ("port", 2)
            ]
        );
    }

    /// Numbering a numbered document again assigns the same ordinals.
    #[test]
    fn test_assembling_numbered_declarations_again_keeps_their_ordinals() {
        let first = document(&["port", "port", "host"]);
        let again = SyntaxDocument::new(
            language(),
            path(),
            Vec::new(),
            first.symbols().to_vec(),
            false,
        );
        assert_eq!(keys(&again), keys(&first));
    }

    /// The provider address keeps the first declaration on its name's address and keeps
    /// every later one apart by its ordinal.
    #[test]
    fn test_repeated_declarations_take_distinct_provider_addresses() {
        let document = document(&["updates > package-ecosystem", "updates > package-ecosystem"]);
        let addresses = document
            .symbols()
            .iter()
            .map(|symbol| symbol.provider_address("yaml", path().as_str()))
            .collect::<Vec<_>>();
        let first = declaration_address("yaml", path().as_str(), "updates > package-ecosystem", 0);
        assert_eq!(addresses, [first.clone(), format!("{first}#1")]);
    }

    /// Long declaration names remain portable; malformed names are counted separately.
    #[test]
    fn test_names_the_contract_refuses_are_left_out_and_counted() {
        let at_bound = "n".repeat(8_192);
        let past_bound = "n".repeat(8_192 + 1);
        let document = document(&[
            "",
            "first\nline",
            at_bound.as_str(),
            past_bound.as_str(),
            "kept",
        ]);
        assert_eq!(
            qualified_names(&document),
            [at_bound.as_str(), past_bound.as_str(), "kept"]
        );
        assert_eq!(document.left_out_declaration_count(), 2);
    }

    #[test]
    fn test_a_document_whose_names_the_contract_accepts_leaves_none_out() {
        let document = document(&["version", "updates"]);
        assert_eq!(document.left_out_declaration_count(), 0);
    }

    /// A declaration nested under a refused one carries the refused bytes in
    /// its own qualified name, so the same rule leaves it out.
    #[test]
    fn test_a_declaration_nested_under_a_refused_name_is_left_out_with_it() {
        let document = document(&["first\nline", "first\nline > child", "kept"]);
        assert_eq!(qualified_names(&document), ["kept"]);
        assert_eq!(document.left_out_declaration_count(), 2);
    }

    /// Repeated long names stay numbered alongside a distinct longer declaration.
    #[test]
    fn test_repeated_long_names_stay_numbered() {
        let at_bound = "n".repeat(8_192);
        let past_bound = "n".repeat(8_192 + 1);
        let document = document(&[at_bound.as_str(), at_bound.as_str(), past_bound.as_str()]);
        assert_eq!(
            keys(&document),
            [
                (at_bound.as_str(), 0),
                (at_bound.as_str(), 1),
                (past_bound.as_str(), 0)
            ]
        );
        assert_eq!(document.left_out_declaration_count(), 0);
    }
}
