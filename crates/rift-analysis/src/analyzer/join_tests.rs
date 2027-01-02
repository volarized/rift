//! The stub and module join through the whole analysis: each paired stub and module
//! declaration answers one symbol, at the module.

use std::collections::BTreeSet;

use rift_protocol::index::PackageSymbol;
use rift_protocol::read::TextRange;
use rift_syntax::ShippedLanguage;

use super::StubForm;
use super::fixture::{package_analysis, package_analysis as analyzed};

const COMMONJS_FORWARDED_EXPORT: &str = "exports.request = req";
const COMMONJS_PACKAGE_ENTRY: &str = "var req = require('./request');
exports = module.exports = create;
function create() {}
exports.request = req;";
const COMMONJS_PACKAGE_TARGET: &str = "var requestRoot = {};
module.exports = requestRoot;";

fn named_commonjs_analysis(
    entry: &str,
    target: &str,
    conflicting_subpath: bool,
    retained: &mut std::collections::BTreeMap<rift_core::ProjectPath, crate::PackageSyntax>,
) -> super::PackageAnalysis {
    let package = rift_protocol::read::PackageIdentity {
        manager: "npm".to_owned(),
        registry: "registry.npmjs.org".to_owned(),
        name: "beacon".to_owned(),
        version: "1.0.0".to_owned(),
    };
    let owner = package.namespace().expect("fixture package owner");
    let origin = super::fixture::origin(&package);
    let language = ShippedLanguage::JavaScript.language();
    let paths = ["index.js", "lib/entry.js", "lib/request.js", "lib/other.js"]
        .map(|path| rift_core::ProjectPath::new(path).expect("fixture path"));
    let texts = [
        "module.exports = require('./lib/entry');",
        entry,
        target,
        "exports.check = function () {};",
    ];
    let keys = texts.map(crate::test_capture::captured_key);
    let sources = paths
        .iter()
        .zip(texts)
        .zip(&keys)
        .map(|((path, source), key)| crate::PackageSource::new(path, source).with_identity(key))
        .collect::<Vec<_>>();
    let metadata_path = rift_core::ProjectPath::new("package.json").expect("metadata path");
    let metadata_source = if conflicting_subpath {
        r#"{"name":"beacon","version":"1.0.0","exports":{".":{"require":"./index.js"},"./lib/request.js":{"require":"./lib/other.js"}}}"#
    } else {
        r#"{"name":"beacon","version":"1.0.0","main":"index.js"}"#
    };
    let metadata = [crate::PackageSource::new(&metadata_path, metadata_source)];
    let mut modules = vec![crate::ModuleObservation::new(
        "beacon",
        sources[0],
        &[],
        &["node", "require"],
    )];
    if conflicting_subpath {
        modules.push(crate::ModuleObservation::new(
            "beacon/lib/request.js",
            sources[3],
            &[],
            &["node", "require"],
        ));
    }
    let input = crate::ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &sources,
        crate::ExactPackageLimits::new(5, 4096),
    )
    .expect("bounded fixture input")
    .with_framework_context(&metadata, &[])
    .expect("captured CommonJS metadata")
    .with_modules(&modules)
    .expect("observed CommonJS entry");
    super::PackageAnalyzer::analyze_with_syntax(input, 1, |source| {
        let path = source.path();
        Some(
            retained
                .entry(path.clone())
                .or_insert_with(|| source.parse().expect("fixture source"))
                .clone(),
        )
    })
    .expect("CommonJS package analyzed")
}

#[test]
fn named_commonjs_forwarding_places_the_declaration_and_exact_export_edge() {
    let mut retained = std::collections::BTreeMap::new();
    let cold = named_commonjs_analysis(
        COMMONJS_PACKAGE_ENTRY,
        COMMONJS_PACKAGE_TARGET,
        false,
        &mut retained,
    );
    let cached = named_commonjs_analysis(
        COMMONJS_PACKAGE_ENTRY,
        COMMONJS_PACKAGE_TARGET,
        false,
        &mut retained,
    );
    assert_eq!(cold.publication(), cached.publication());
    let root = symbol_at(&cold, "lib/request.js", "requestRoot")
        .expect("named forwarding admits the exact local declaration");
    let root_id = rift_protocol::identity::SymbolAddress::parse(root.symbol.as_str())
        .expect("defining package identity");
    assert_eq!(
        root_id.qualified_path(),
        ["beacon", "lib", "request.js", "requestRoot"]
    );
    let alias = cold
        .publication()
        .declarations
        .iter()
        .find(|row| row.symbol.as_str().ends_with("#request"))
        .expect("named forward published");
    let alias_id = rift_protocol::identity::SymbolAddress::parse(alias.symbol.as_str())
        .expect("forwarded package identity");
    assert_eq!(
        alias_id.qualified_path(),
        ["beacon", "lib", "entry.js", "request"]
    );
    assert!(alias.public);
    assert_eq!(alias.source, COMMONJS_FORWARDED_EXPORT);
    assert!(cold.publication().edges.iter().any(|edge| {
        edge.from == alias.symbol
            && edge.to == root.symbol
            && edge.kinds.contains(&rift_protocol::read::EdgeKind::Aliases)
            && edge
                .occurrence
                .as_ref()
                .is_some_and(|at| at.unit == alias.unit && at.range == alias.range)
    }));
    let changed = COMMONJS_PACKAGE_ENTRY.replace("'./request'", "selected");
    let reopened = named_commonjs_analysis(&changed, COMMONJS_PACKAGE_TARGET, false, &mut retained);
    let fresh = named_commonjs_analysis(
        &changed,
        COMMONJS_PACKAGE_TARGET,
        false,
        &mut std::collections::BTreeMap::new(),
    );
    assert_eq!(reopened.publication(), fresh.publication());
    assert!(
        !reopened
            .publication()
            .edges
            .iter()
            .any(|edge| edge.from == alias.symbol)
    );
}

#[test]
fn named_commonjs_forwarding_refuses_unproved_or_colliding_owners() {
    let rebound = COMMONJS_PACKAGE_ENTRY.replace(
        COMMONJS_FORWARDED_EXPORT,
        "req = function () {}; exports.request = req",
    );
    let shadowed = format!("function require() {{ return {{}}; }}{COMMONJS_PACKAGE_ENTRY}");
    let conditional = COMMONJS_PACKAGE_TARGET.replace(
        "module.exports = requestRoot;",
        "if (enabled) module.exports = requestRoot;",
    );
    let conditional_require = format!("if (enabled) {COMMONJS_PACKAGE_ENTRY}");
    let conditional_initialization = format!("if (enabled) {COMMONJS_PACKAGE_TARGET}");
    let esm = format!("{COMMONJS_PACKAGE_TARGET} export const marker = 1;");
    let dynamic = COMMONJS_PACKAGE_ENTRY.replace("'./request'", "selected");
    let lexical_collision = format!("let request; {COMMONJS_PACKAGE_ENTRY}");
    for (entry, target, conflict) in [
        (rebound.as_str(), COMMONJS_PACKAGE_TARGET, false),
        (shadowed.as_str(), COMMONJS_PACKAGE_TARGET, false),
        (COMMONJS_PACKAGE_ENTRY, conditional.as_str(), false),
        (conditional_require.as_str(), COMMONJS_PACKAGE_TARGET, false),
        (
            COMMONJS_PACKAGE_ENTRY,
            conditional_initialization.as_str(),
            false,
        ),
        (COMMONJS_PACKAGE_ENTRY, esm.as_str(), false),
        (dynamic.as_str(), COMMONJS_PACKAGE_TARGET, false),
        (lexical_collision.as_str(), COMMONJS_PACKAGE_TARGET, false),
        (COMMONJS_PACKAGE_ENTRY, COMMONJS_PACKAGE_TARGET, true),
    ] {
        let result = named_commonjs_analysis(
            entry,
            target,
            conflict,
            &mut std::collections::BTreeMap::new(),
        );
        // Without a forward the file is named by its path, unless another file's entry has
        // that name.
        let root = symbol_at(&result, "lib/request.js", "requestRoot").map(|row| {
            rift_protocol::identity::SymbolAddress::parse(row.symbol.as_str())
                .expect("package identity")
                .qualified_path()
                .clone()
        });
        assert_eq!(
            root,
            (!conflict).then(|| ["beacon", "lib", "request.js", "requestRoot"]
                .map(str::to_owned)
                .to_vec()),
            "{entry:?}, {target:?}, conflicting subpath={conflict}"
        );
        assert!(
            !result.publication().declarations.iter().any(|row| {
                row.symbol.as_str().ends_with("#request") && row.source == COMMONJS_FORWARDED_EXPORT
            }),
            "{entry:?}, {target:?}, conflicting subpath={conflict}"
        );
    }
}

fn conditional_analysis(files: Vec<(&str, &str)>) -> super::PackageAnalysis {
    let package = rift_protocol::read::PackageIdentity {
        manager: "npm".to_owned(),
        registry: "registry.npmjs.org".to_owned(),
        name: "beacon".to_owned(),
        version: "1.0.0".to_owned(),
    };
    let owner = package.namespace().expect("fixture package owner");
    let origin = super::fixture::origin(&package);
    let language = ShippedLanguage::TypeScript.language();
    let files = files
        .into_iter()
        .map(|(path, text)| (rift_core::ProjectPath::new(path).expect("path"), text))
        .collect::<Vec<_>>();
    assert_eq!(files.len(), 4);
    let sources = files
        .iter()
        .map(|(path, text)| crate::PackageSource::new(path, text))
        .collect::<Vec<_>>();
    assert_eq!(sources[0].path().as_str(), "dist/index.d.mts");
    assert_eq!(sources[1].path().as_str(), "dist/index.mjs");
    assert_eq!(sources[2].path().as_str(), "dist/index.d.cts");
    assert_eq!(sources[3].path().as_str(), "dist/index.cjs");
    let metadata_path = rift_core::ProjectPath::new("package.json").expect("metadata path");
    let metadata_text = r#"{"name":"beacon","version":"1.0.0","exports":{".":{"import":{"types":"./dist/index.d.mts","default":"./dist/index.mjs"},"require":{"types":"./dist/index.d.cts","default":"./dist/index.cjs"}}}}"#;
    let metadata = [crate::PackageSource::new(&metadata_path, metadata_text)];
    let esm = [sources[0]];
    let cjs = [sources[2]];
    let modules = [
        crate::ModuleObservation::new("beacon", sources[1], &esm, &["import"]),
        crate::ModuleObservation::new("beacon", sources[3], &cjs, &["require"]),
    ];
    let bytes = sources
        .iter()
        .map(|source| u64::try_from(source.text().len()).expect("source bytes"))
        .sum::<u64>()
        + u64::try_from(
            metadata_text.len() + 2 * "beacon".len() + "import".len() + "require".len(),
        )
        .expect("captured observation bytes");
    let input = crate::ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &sources,
        crate::ExactPackageLimits::new(5, bytes),
    )
    .expect("bounded fixture input")
    .with_framework_context(&metadata, &[])
    .expect("captured conditional exports")
    .with_modules(&modules)
    .expect("separate import and require observations");
    super::PackageAnalyzer::analyze(input, 1).expect("conditional package analysis")
}

fn syntax_element_analysis(files: Vec<(&str, &str)>) -> super::PackageAnalysis {
    let runtime = rift_protocol::read::RuntimeIdentity {
        runtime: "node".to_owned(),
        version: "26.11.1".to_owned(),
    };
    let owner = runtime.namespace().expect("fixture runtime owner");
    let origin = rift_core::ContributionOrigin::new(
        Some(rift_core::SourceLocation::Stdlib {
            runtime: Some(runtime),
        }),
        rift_core::SourceKind::Authored,
    )
    .expect("authored runtime source");
    let companion = rift_protocol::read::PackageIdentity {
        manager: "npm".to_owned(),
        registry: "registry.npmjs.org".to_owned(),
        name: "@types/node".to_owned(),
        version: "26.6.4".to_owned(),
    };
    let physical_owner = companion.namespace().expect("companion package owner");
    let physical_origin = super::fixture::origin(&companion);
    let physical_unit = rift_core::SourceUnitId::for_owner(physical_owner, "fs.d.ts")
        .expect("archive-root-relative companion path");
    let language = ShippedLanguage::TypeScript.language();
    let files = files
        .into_iter()
        .map(|(path, text)| (rift_core::ProjectPath::new(path).expect("path"), text))
        .collect::<Vec<_>>();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].0.as_str(), "lib/fs.d.ts");
    assert_eq!(files[1].0.as_str(), "lib/fs.js");
    let sources = [
        crate::PackageSource::new(&files[0].0, files[0].1)
            .with_source_unit(&physical_unit, &physical_origin)
            .expect("physical companion source"),
        crate::PackageSource::new(&files[1].0, files[1].1),
    ];
    let declarations = [sources[0]];
    let modules = [crate::ModuleObservation::new(
        "fs",
        sources[1],
        &declarations,
        &[],
    )];
    let bytes = sources
        .iter()
        .map(|source| u64::try_from(source.text().len()).expect("source bytes"))
        .sum::<u64>()
        + u64::try_from("fs".len()).expect("module bytes");
    let input = crate::ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &sources,
        crate::ExactPackageLimits::new(2, bytes),
    )
    .expect("bounded runtime fixture input")
    .with_modules(&modules)
    .expect("captured builtin module observation");
    super::PackageAnalyzer::analyze(input, 1).expect("runtime module analysis")
}

/// The physical declaration captured under `path` as `qualified_name`.
fn symbol_at<'publication>(
    analysis: &'publication super::PackageAnalysis,
    path: &str,
    qualified_name: &str,
) -> Option<&'publication PackageSymbol> {
    declaration_at(analysis, path, (qualified_name, 0))
}

/// The binding of the declaration `(qualified_name, declaration_ordinal)` at `path`.
fn declaration_at<'publication>(
    analysis: &'publication super::PackageAnalysis,
    path: &str,
    (qualified_name, ordinal): (&str, usize),
) -> Option<&'publication PackageSymbol> {
    let held = analysis
        .files()
        .iter()
        .find(|held| held.file().path().as_str() == path)?;
    let syntax = held.file().syntax().symbols().iter().find(|symbol| {
        symbol.qualified_name == qualified_name && symbol.declaration_ordinal == ordinal
    })?;
    let unit = analysis
        .publication()
        .units
        .iter()
        .find(|unit| unit.unit.as_str() == held.placement.unit().to_string())?;
    analysis.publication().declarations.iter().find(|symbol| {
        symbol.unit == unit.unit
            && symbol.range.start == syntax.item_range.start
            && symbol.range.end == syntax.item_range.end
    })
}

fn object_for<'publication>(
    analysis: &'publication super::PackageAnalysis,
    declaration: &PackageSymbol,
) -> &'publication rift_protocol::read::Symbol {
    let mut objects = analysis
        .publication()
        .objects
        .iter()
        .filter(|object| object.fqdn.as_ref() == Some(&declaration.symbol));
    let object = objects
        .next()
        .expect("a declaration refers to one logical object");
    assert!(objects.next().is_none(), "one ID names one logical object");
    for index in &declaration.signature_indices {
        assert!(usize::try_from(*index).is_ok_and(|index| index < object.signatures.len()));
    }
    for index in &declaration.type_indices {
        assert!(usize::try_from(*index).is_ok_and(|index| index < object.types.len()));
    }
    for index in &declaration.documentation_indices {
        assert!(usize::try_from(*index).is_ok_and(|index| index < object.documentation.len()));
    }
    object
}

fn signature_displays<'publication>(
    analysis: &'publication super::PackageAnalysis,
    symbol: &PackageSymbol,
) -> Vec<&'publication str> {
    object_for(analysis, symbol)
        .signatures
        .iter()
        .map(|signature| signature.display.as_str())
        .collect()
}

fn binding_signature_displays<'publication>(
    analysis: &'publication super::PackageAnalysis,
    declaration: &PackageSymbol,
) -> Vec<&'publication str> {
    let object = object_for(analysis, declaration);
    declaration
        .signature_indices
        .iter()
        .map(|index| {
            object.signatures[usize::try_from(*index).expect("validated signature index")]
                .display
                .as_str()
        })
        .collect()
}

fn assert_unique_identities(analysis: &super::PackageAnalysis) {
    let publication = analysis.publication();
    let identities: BTreeSet<&str> = publication
        .objects
        .iter()
        .filter_map(|symbol| {
            symbol
                .fqdn
                .as_ref()
                .map(rift_protocol::identity::SymbolAddress::as_str)
        })
        .collect();
    assert_eq!(
        identities.len(),
        publication
            .objects
            .iter()
            .filter(|object| object.fqdn.is_some())
            .count(),
        "no two records share one identity"
    );
    assert!(
        publication
            .declarations
            .iter()
            .all(|declaration| identities.contains(declaration.symbol.as_str()))
    );
}

/// A stub's `typing.overload` forms join the implementation into one symbol: the
/// implementation source and documentation, with each stub signature bound to its
/// original declaration. Both files reach one logical object through their own bindings.
#[test]
fn test_a_python_stub_joins_its_module_into_one_symbol_per_name() {
    let publication = analyzed(
        ShippedLanguage::Python,
        vec![
            (
                "mod.pyi",
                "from typing import overload\n\n@overload\ndef f(x: int) -> int: ...\n@overload\ndef f(x: str) -> str: ...\ndef stubbed(flag: bool) -> None: ...\n",
            ),
            (
                "mod.py",
                "def f(x):\n    \"\"\"Return x unchanged.\"\"\"\n    return x\n\ndef helper():\n    return 1\n",
            ),
        ],
    );

    let joined = symbol_at(&publication, "mod.py", "f").expect("f answers at the module");
    let stub_signatures: Vec<&str> = [("f", 0), ("f", 1)]
        .into_iter()
        .flat_map(|form| {
            binding_signature_displays(
                &publication,
                declaration_at(&publication, "mod.pyi", form).expect("retained stub form"),
            )
        })
        .collect();
    assert_eq!(
        stub_signatures,
        ["def f(x: int) -> int:", "def f(x: str) -> str:"]
    );
    assert_eq!(
        stub_signatures.first().copied(),
        Some("def f(x: int) -> int:")
    );
    assert_eq!(
        binding_signature_displays(&publication, joined),
        ["def f(x):"]
    );
    assert!(
        object_for(&publication, joined)
            .documentation
            .iter()
            .any(|documentation| documentation.text.contains("Return x unchanged."))
    );
    assert!(joined.source.starts_with("def f(x):"));
    assert!(joined.public);
    let document = publication
        .publication()
        .documents
        .iter()
        .find(|document| document.identity == joined.symbol.as_str())
        .expect("the joined symbol ranks under one document");
    assert_eq!(document.signature.as_deref(), Some("def f(x: int) -> int:"));
    for form in [("f", 0), ("f", 1)] {
        let binding =
            declaration_at(&publication, "mod.pyi", form).expect("each stub form is retained");
        assert_eq!(binding.symbol, joined.symbol);
    }
    assert_eq!(
        publication
            .publication()
            .declarations
            .iter()
            .filter(|binding| binding.symbol == joined.symbol)
            .count(),
        3,
        "two overload forms and one implementation retain their bindings"
    );
    assert!(
        symbol_at(&publication, "mod.pyi", "stubbed").is_some_and(|stubbed| stubbed.public),
        "a stub name the module lacks answers from the stub"
    );
    assert!(
        symbol_at(&publication, "mod.py", "helper").is_some_and(|helper| !helper.public),
        "the stub defines the public set"
    );
    assert_unique_identities(&publication);
}

/// When the module repeats the overload forms before its implementation, every form is a
/// declaration of the one symbol, and the implementation form answers with its own source.
#[test]
fn test_a_module_repeating_its_overloads_answers_at_the_implementation_form() {
    let overloads = "from typing import overload\n\n@overload\ndef f(x: int) -> int: ...\n@overload\ndef f(x: str) -> str: ...\n";
    let module = format!("{overloads}def f(x):\n    return x\n");
    let publication = analyzed(
        ShippedLanguage::Python,
        vec![("mod.pyi", overloads), ("mod.py", module.as_str())],
    );

    let joined = declaration_at(&publication, "mod.py", ("f", 2)).expect("the implementation form");
    assert!(joined.public);
    assert!(joined.source.starts_with("def f(x):"));
    assert_eq!(
        binding_signature_displays(&publication, joined),
        ["def f(x):"]
    );
    let stub_signatures: Vec<&str> = [("f", 0), ("f", 1)]
        .into_iter()
        .flat_map(|form| {
            binding_signature_displays(
                &publication,
                declaration_at(&publication, "mod.pyi", form).expect("retained stub form"),
            )
        })
        .collect();
    assert_eq!(
        stub_signatures,
        ["def f(x: int) -> int:", "def f(x: str) -> str:"]
    );
    for form in [("f", 0), ("f", 1)] {
        assert_eq!(
            declaration_at(&publication, "mod.pyi", form)
                .expect("a retained stub form")
                .symbol,
            joined.symbol,
            "{form:?}"
        );
        assert!(
            declaration_at(&publication, "mod.py", form).is_some_and(|symbol| symbol.public),
            "every declaration of the public symbol is public: {form:?}"
        );
    }
}

#[test]
fn python_package_visibility_keeps_protocol_methods_of_public_classes() {
    let source = r"def __module__(): pass
def _helper(): pass

class Session:
    def __init__(self): pass
    def __enter__(self): return self
    def __exit__(self, *args): pass
    def __mangled(self): pass
    __data__ = 'metadata'

    class PublicNested:
        def __iter__(self): pass

    class _PrivateNested:
        def open(self): pass

class _ValidatedRequest:
    url: str
    method: str

    def __call__(self): pass

    class Nested:
        def open(self): pass
";
    let analysis = analyzed(ShippedLanguage::Python, vec![("mod.py", source)]);
    for (name, public) in [
        ("Session", true),
        ("Session.__init__", true),
        ("Session.__enter__", true),
        ("Session.__exit__", true),
        ("Session.__mangled", false),
        ("Session.__data__", false),
        ("Session.PublicNested", true),
        ("Session.PublicNested.__iter__", true),
        ("Session._PrivateNested", false),
        ("Session._PrivateNested.open", false),
        ("_ValidatedRequest", false),
        ("_ValidatedRequest.url", false),
        ("_ValidatedRequest.method", false),
        ("_ValidatedRequest.__call__", false),
        ("_ValidatedRequest.Nested", false),
        ("_ValidatedRequest.Nested.open", false),
        ("__module__", false),
        ("_helper", false),
    ] {
        let declaration = symbol_at(&analysis, "mod.py", name).expect(name);
        assert_eq!(declaration.public, public, "{name}");
        assert_eq!(
            analysis
                .publication()
                .documents
                .iter()
                .any(|document| document.identity == declaration.symbol.as_str()),
            public,
            "{name}",
        );
    }
    let constructor = symbol_at(&analysis, "mod.py", "Session.__init__").expect("constructor");
    let session = symbol_at(&analysis, "mod.py", "Session").expect("class");
    assert_eq!(
        object_for(&analysis, constructor).container.as_ref(),
        Some(&session.symbol)
    );
    assert!(
        object_for(&analysis, constructor)
            .kinds
            .contains(&rift_protocol::read::SymbolKind::Constructor)
    );
    let field =
        symbol_at(&analysis, "mod.py", "_ValidatedRequest.url").expect("retained private field");
    let private =
        symbol_at(&analysis, "mod.py", "_ValidatedRequest").expect("retained private owner");
    assert_eq!(
        object_for(&analysis, field).container.as_ref(),
        Some(&private.symbol)
    );
}

#[test]
fn python_package_visibility_distinguishes_reopened_classes_from_mixed_owners() {
    let source = r"class Reopened:
    def __enter__(self): return self

class Reopened:
    def __enter__(self): return self

class Mixed:
    def __enter__(self): return self

def Mixed():
    def __enter__(): pass
    return __enter__
";
    let analysis = analyzed(ShippedLanguage::Python, vec![("mod.py", source)]);
    let held = &analysis.files()[0];
    let first = declaration_at(&analysis, "mod.py", ("Reopened.__enter__", 0))
        .expect("first authored class method");
    let second = declaration_at(&analysis, "mod.py", ("Reopened.__enter__", 1))
        .expect("second authored class method");
    assert_eq!(first.symbol, second.symbol);
    assert_ne!(first.range, second.range);
    assert!(first.public && second.public);
    let mixed = held
        .file()
        .syntax()
        .symbols()
        .iter()
        .filter(|symbol| symbol.qualified_name == "Mixed.__enter__")
        .map(|symbol| symbol.kind)
        .collect::<Vec<_>>();
    assert_eq!(mixed, ["method", "function"]);
    assert!(!held.is_public("Mixed.__enter__"));
}

#[test]
fn python_package_visibility_hides_definitions_inside_private_functions() {
    let source = r"def _helper():
    def inner(): pass

class Session:
    def _prepare(self):
        self.url = 1
        def step(): pass

    def open(self):
        self._handle = 1
        def step(): pass
";
    let analysis = analyzed(ShippedLanguage::Python, vec![("mod.py", source)]);
    let held = &analysis.files()[0];
    for (name, public) in [
        ("_helper", false),
        ("_helper.inner", false),
        ("Session.url", true),
        ("Session._prepare", false),
        ("Session._prepare.step", false),
        ("Session._handle", false),
        ("Session.open.step", true),
    ] {
        assert!(
            held.file()
                .syntax()
                .symbols()
                .iter()
                .any(|symbol| symbol.qualified_name == name),
            "{name}"
        );
        assert_eq!(held.is_public(name), public, "{name}");
    }
}

#[test]
fn python_package_visibility_adds_the_names_a_module_lists() {
    let source = r#"from .other import imported as imported

__all__ = ["Session", "_listed", "imported"]

class Session:
    def __init__(self): pass
    def _hidden(self): pass

class Unlisted:
    def open(self): pass

class _Private:
    def open(self): pass

class _Unlisted:
    def open(self): pass

def _listed(): pass
def unlisted(): pass
def _unlisted(): pass

__all__ += ("_Private", "LIMIT")
LIMIT = 1
OTHER = 2
"#;
    let analysis = analyzed(
        ShippedLanguage::Python,
        vec![
            ("pkg/mod.py", source),
            (
                "pkg/other.py",
                "def imported(): pass
",
            ),
            (
                "pkg/empty.py",
                "__all__ = []
def run(): pass
",
            ),
            (
                "pkg/computed.py",
                "__all__ = ['run'] + names()
def run(): pass
def open(): pass
def _hidden(): pass
",
            ),
        ],
    );
    for (path, name, public) in [
        ("pkg/mod.py", "Session", true),
        ("pkg/mod.py", "Session.__init__", true),
        ("pkg/mod.py", "Session._hidden", false),
        ("pkg/mod.py", "Unlisted", true),
        ("pkg/mod.py", "Unlisted.open", true),
        ("pkg/mod.py", "_Private", true),
        ("pkg/mod.py", "_Private.open", true),
        ("pkg/mod.py", "_listed", true),
        ("pkg/mod.py", "unlisted", true),
        ("pkg/mod.py", "_Unlisted", false),
        ("pkg/mod.py", "_Unlisted.open", false),
        ("pkg/mod.py", "_unlisted", false),
        ("pkg/mod.py", "LIMIT", true),
        ("pkg/mod.py", "OTHER", true),
        ("pkg/mod.py", "__all__", false),
        ("pkg/other.py", "imported", true),
        ("pkg/empty.py", "run", true),
        ("pkg/empty.py", "__all__", false),
        ("pkg/computed.py", "run", true),
        ("pkg/computed.py", "open", true),
        ("pkg/computed.py", "_hidden", false),
    ] {
        let held = analysis
            .files()
            .iter()
            .find(|file| file.file().path().as_str() == path)
            .expect(path);
        assert!(
            held.file()
                .syntax()
                .symbols()
                .iter()
                .any(|symbol| symbol.qualified_name == name),
            "{path} {name}"
        );
        assert_eq!(held.is_public(name), public, "{path} {name}");
        let declaration = symbol_at(&analysis, path, name).expect(name);
        assert_eq!(declaration.public, public, "{path} {name}");
    }
    assert!(
        analysis.files().iter().all(|file| file.is_public(".")),
        "a module stays public whatever it lists"
    );
}

/// `__all__` states what a star import binds. Another module may still re-export a name it
/// omits, or extend the class, so the omission hides nothing.
#[test]
fn python_package_visibility_keeps_the_names_a_module_omits_from_its_list() {
    let analysis = analyzed(
        ShippedLanguage::Python,
        vec![
            (
                "pkg/__init__.py",
                "from .client import Reexported as Reexported
from .client import Imported
",
            ),
            (
                "pkg/client.py",
                "__all__ = ['Client', '_listed']
class BaseClient:
    def build_request(self): pass
    def _send(self):
        sent = 1
class Client(BaseClient): pass
class Reexported:
    def run(self): pass
class Imported:
    def run(self): pass
class Extended:
    def run(self): pass
def _listed(): pass
",
            ),
            (
                "pkg/other.py",
                "from .client import Extended
class Derived(Extended): pass
",
            ),
        ],
    );
    let held = analysis
        .files()
        .iter()
        .find(|file| file.file().path().as_str() == "pkg/client.py")
        .expect("module");
    for (name, public) in [
        ("Client", true),
        ("BaseClient", true),
        ("BaseClient.build_request", true),
        ("BaseClient._send", false),
        ("BaseClient._send.sent", false),
        ("Reexported", true),
        ("Reexported.run", true),
        ("Imported", true),
        ("Imported.run", true),
        ("Extended", true),
        ("Extended.run", true),
        ("_listed", true),
        ("__all__", false),
    ] {
        assert_eq!(held.is_public(name), public, "{name}");
        let declaration = symbol_at(&analysis, "pkg/client.py", name).expect(name);
        assert_eq!(declaration.public, public, "{name}");
    }
}

/// A stub member whose class joined the module names the class the module declares as its
/// container.
#[test]
fn test_a_stub_member_of_a_joined_class_names_the_module_class_as_container() {
    let publication = analyzed(
        ShippedLanguage::Python,
        vec![
            (
                "mod.pyi",
                "class Client:\n    def open(self) -> int: ...\n    def close(self) -> None: ...\n",
            ),
            (
                "mod.py",
                "class Client:\n    def open(self):\n        return 1\n",
            ),
        ],
    );

    let class = symbol_at(&publication, "mod.py", "Client").expect("the class joins");
    let close = symbol_at(&publication, "mod.pyi", "Client.close").expect("stub-only member");
    assert_eq!(
        object_for(&publication, close).container.as_ref(),
        Some(&class.symbol)
    );
    assert!(symbol_at(&publication, "mod.py", "Client.open").is_some_and(|open| open.public));
    assert_eq!(
        symbol_at(&publication, "mod.pyi", "Client.open")
            .expect("the stub member binding")
            .symbol,
        symbol_at(&publication, "mod.py", "Client.open")
            .expect("the module member binding")
            .symbol
    );
}

/// A `.d.ts` declaration file joins the `.js` module beside it: the stub's signature over
/// the module's address, and an interface the module cannot declare answers from the stub.
#[test]
fn test_a_typescript_declaration_file_joins_its_javascript_module() {
    let publication = analyzed(
        ShippedLanguage::TypeScript,
        vec![
            (
                "index.d.ts",
                "export declare function open(path: string): Handle;\nexport declare const version: string;\nexport interface Handle {\n  close(): void;\n}\n",
            ),
            (
                "index.js",
                "export function open(path) {\n  return { close() {} };\n}\nexport const version = \"1.0.0\";\nfunction internal() {}\n",
            ),
        ],
    );

    let open = symbol_at(&publication, "index.js", "open").expect("open joins");
    let stub_open = symbol_at(&publication, "index.d.ts", "open").expect("the stub binding");
    assert_eq!(
        binding_signature_displays(&publication, stub_open),
        ["function open(path: string): Handle"]
    );
    assert_eq!(
        binding_signature_displays(&publication, open),
        ["function open(path)"]
    );
    assert!(open.public);
    assert!(symbol_at(&publication, "index.js", "version").is_some_and(|value| value.public));
    assert_eq!(
        symbol_at(&publication, "index.d.ts", "open")
            .expect("the stub binding")
            .symbol,
        open.symbol
    );
    assert!(symbol_at(&publication, "index.d.ts", "Handle").is_some());
    let close = symbol_at(&publication, "index.d.ts", "Handle.close").expect("a member signature");
    assert_eq!(signature_displays(&publication, close), ["close(): void"]);
    assert!(symbol_at(&publication, "index.js", "internal").is_some_and(|value| !value.public));
    assert_unique_identities(&publication);
}

/// A stub form that renders no signature leaves the module's own: the `.d.ts` declares
/// `parse` as a `const`, and the module's `function parse(text)` keeps its signature.
#[test]
fn test_a_joined_symbol_keeps_the_module_signature_when_no_stub_form_renders_one() {
    let publication = analyzed(
        ShippedLanguage::TypeScript,
        vec![
            (
                "index.d.ts",
                "export declare const parse: (text: string) => Node;\n",
            ),
            (
                "index.js",
                "export function parse(text) {\n  return text;\n}\n",
            ),
        ],
    );

    let parse = symbol_at(&publication, "index.js", "parse").expect("parse joins");
    assert_eq!(
        signature_displays(&publication, parse),
        ["function parse(text)"]
    );
    assert_eq!(
        object_for(&publication, parse)
            .signatures
            .first()
            .map(|signature| signature.display.as_str()),
        Some("function parse(text)")
    );
    assert_eq!(
        symbol_at(&publication, "index.d.ts", "parse")
            .expect("the stub binding")
            .symbol,
        parse.symbol
    );
}

/// Matching declaration files share the holder while implementations remain distinct.
#[test]
fn test_a_declaration_file_joins_its_esm_and_commonjs_builds() {
    let publication = conditional_analysis(vec![
        (
            "dist/index.d.mts",
            "export declare function load(path: string): Buffer;\n",
        ),
        (
            "dist/index.mjs",
            "export function load(path) {\n  return path;\n}\n",
        ),
        (
            "dist/index.d.cts",
            "export declare function load(path: string, flag: boolean): Buffer;\n",
        ),
        (
            "dist/index.cjs",
            "function load(path, flag) {\n  return path;\n}\nmodule.exports = { load };\n",
        ),
    ]);

    let esm = symbol_at(&publication, "dist/index.mjs", "load").expect("the ESM build joins");
    let esm_stub =
        symbol_at(&publication, "dist/index.d.mts", "load").expect("the ESM stub binding");
    assert_eq!(
        binding_signature_displays(&publication, esm_stub),
        ["function load(path: string): Buffer"]
    );
    assert_eq!(
        binding_signature_displays(&publication, esm),
        ["function load(path)"]
    );
    assert!(esm.public);
    let commonjs = symbol_at(&publication, "dist/index.cjs", "load").expect("the CJS build joins");
    let commonjs_stub =
        symbol_at(&publication, "dist/index.d.cts", "load").expect("the CJS stub binding");
    assert_eq!(
        binding_signature_displays(&publication, commonjs_stub),
        ["function load(path: string, flag: boolean): Buffer"]
    );
    assert_eq!(
        binding_signature_displays(&publication, commonjs),
        ["function load(path, flag)"]
    );
    assert_eq!(esm_stub.symbol, esm.symbol);
    assert_eq!(commonjs_stub.symbol, esm_stub.symbol);
    assert_ne!(commonjs.symbol, esm.symbol);
    assert_unique_identities(&publication);
}

/// Captured Node module observations join declarations from their physical package owner.
#[test]
fn test_syntax_element_declare_module_members_join_the_runtime_module() {
    let declarations_source = "declare module \"fs\" {\n    export function readFile(path: string, callback: (data: string) => void): void;\n    export function readFile(path: string, encoding: string, callback: (data: string) => void): void;\n    export function watch(path: string): void;\n}\n";
    let publication = syntax_element_analysis(vec![
        ("lib/fs.d.ts", declarations_source),
        (
            "lib/fs.js",
            "'use strict';\n\nfunction readFile(path, options, callback) {\n  callback = callback || options;\n}\n\nmodule.exports = {\n  readFile,\n};\n",
        ),
    ]);

    let read_file = symbol_at(&publication, "lib/fs.js", "readFile").expect("readFile joins");
    assert_eq!(
        binding_signature_displays(&publication, read_file),
        ["function readFile(path, options, callback)"]
    );
    assert!(read_file.public);
    assert!(
        symbol_at(&publication, "lib/fs.d.ts", "\"fs\".watch").is_some_and(|watch| watch.public)
    );
    let companion = publication
        .publication()
        .units
        .iter()
        .find(|unit| unit.path.0 == "fs.d.ts")
        .expect("original companion member");
    let mut overloads = publication
        .publication()
        .declarations
        .iter()
        .filter(|binding| binding.unit == companion.unit && binding.symbol == read_file.symbol)
        .collect::<Vec<_>>();
    overloads.sort_by_key(|binding| binding.range.start);
    assert_eq!(overloads.len(), 2, "{overloads:?}");
    for (binding, expected) in overloads.iter().zip([
        "function readFile(path: string, callback: (data: string) => void): void",
        "function readFile(path: string, encoding: string, callback: (data: string) => void): void",
    ]) {
        assert_eq!(
            binding_signature_displays(&publication, binding),
            [expected]
        );
        let start = usize::try_from(binding.range.start).expect("portable source start");
        let end = usize::try_from(binding.range.end).expect("portable source end");
        assert_eq!(binding.source, declarations_source[start..end]);
    }
    assert_eq!(
        publication
            .publication()
            .declarations
            .iter()
            .filter(|binding| binding.symbol == read_file.symbol)
            .count(),
        3
    );
    let unit =
        rift_core::SourceUnitId::parse(companion.unit.as_str()).expect("physical companion unit");
    assert_eq!(unit.key().as_str(), "fs.d.ts");
    assert!(unit.source_owner().is_some_and(|owner| matches!(owner,
        rift_protocol::identity::SymbolNamespace::Package { manager, name, .. }
            if manager == "npm" && name == "@types/node")));
    assert!(
        publication
            .files()
            .iter()
            .any(|held| held.file.path().as_str() == "lib/fs.d.ts")
    );
}

/// A module the package ships no stub for answers under its own rules, beside the modules a
/// stub joined.
#[test]
fn test_an_unstubbed_module_of_a_stubbed_package_answers() {
    let publication = analyzed(
        ShippedLanguage::Python,
        vec![
            ("pkg/__init__.pyi", "def start(port: int) -> None: ...\n"),
            ("pkg/__init__.py", "def start(port):\n    pass\n"),
            (
                "pkg/helpers.py",
                "def format_port(port):\n    return str(port)\n\ndef _private():\n    pass\n",
            ),
        ],
    );

    assert!(symbol_at(&publication, "pkg/__init__.py", "start").is_some_and(|start| start.public));
    assert!(
        symbol_at(&publication, "pkg/helpers.py", "format_port").is_some_and(|value| value.public)
    );
    assert!(
        symbol_at(&publication, "pkg/helpers.py", "_private").is_some_and(|value| !value.public)
    );
}

/// The publication addresses a joined declaration at its module; the analysis keeps each
/// stub form's identity and range beside it, so a position inside the stub names the joined
/// declaration.
#[test]
fn test_a_joined_declaration_records_its_stub_forms_and_ranges() {
    let stub = "from typing import overload\n\n@overload\ndef f(x: int) -> int: ...\n@overload\ndef f(x: str) -> str: ...\n";
    let analysis = package_analysis(
        ShippedLanguage::Python,
        vec![("mod.pyi", stub), ("mod.py", "def f(x):\n    return x\n")],
    );
    let module = analysis
        .files()
        .iter()
        .find(|held| held.file().path().as_str() == "mod.py")
        .expect("the module is analyzed");
    let forms = module.stub_forms("f");
    let stub_file = analysis
        .files()
        .iter()
        .find(|held| held.file().path().as_str() == "mod.pyi")
        .expect("the stub is analyzed");
    assert_eq!(stub_file.placement.identity_path(), "pypi/beacon/mod.pyi");

    let identities: Vec<String> = forms
        .iter()
        .map(|form| form.identity().as_str().to_owned())
        .collect();
    assert_eq!(
        identities,
        [
            rift_core::declaration_address("python", stub_file.placement.identity_path(), "f", 0),
            rift_core::declaration_address("python", stub_file.placement.identity_path(), "f", 1),
        ]
    );
    assert!(forms.iter().all(|form| form.path().0 == "mod.pyi"));
    let first = stub.find("@overload").expect("the first form");
    let second = stub.rfind("@overload").expect("the second form");
    let ranges: Vec<&TextRange> = forms.iter().map(StubForm::range).collect();
    assert_eq!(ranges[0].start, u64::try_from(first).expect("offset"));
    assert_eq!(ranges[1].start, u64::try_from(second).expect("offset"));
    assert_eq!(
        ranges[1].end,
        u64::try_from(stub.trim_end().len()).expect("offset")
    );
    assert!(module.stub_forms("missing").is_empty());
    assert!(
        stub_file.stub_forms("f").is_empty(),
        "a stub records no forms"
    );
}

/// Variants of a public enum are public, as items of a public trait are.
#[test]
fn test_variants_of_a_public_enum_are_public() {
    let publication = analyzed(
        ShippedLanguage::Rust,
        vec![(
            "src/lib.rs",
            "pub enum Shape {\n    Circle,\n    Square,\n}\nenum Hidden {\n    Inner,\n}\n",
        )],
    );

    let public: Vec<&str> = publication
        .files()
        .iter()
        .flat_map(|held| held.file().syntax().symbols())
        .filter(|syntax| {
            symbol_at(&publication, "src/lib.rs", &syntax.qualified_name)
                .is_some_and(|binding| binding.public)
        })
        .map(|symbol| symbol.qualified_name.as_str())
        .collect();
    assert_eq!(public, ["Shape", "Shape::Circle", "Shape::Square"]);
    let variant = symbol_at(&publication, "src/lib.rs", "Shape::Circle").expect("a variant");
    assert_eq!(object_for(&publication, variant).kind.0, "variant");
}

/// Global ingestion reads a registry archive, selects its files, and analyzes them; the same
/// path runs here over a small package: tests leave through the `[source] exclude` patterns
/// the caller passes, build output never reaches the analysis, documentation follows the
/// built-in rules, and the stub joins its module.
#[cfg(feature = "archive")]
#[test]
fn test_a_package_archive_is_selected_and_analyzed_as_global_ingestion_does() {
    use std::io::Write as _;

    use rift_core::{ContributionOrigin, SourceKind, SourceLocation};
    use rift_protocol::documentation::DocumentationConfiguration;
    use rift_protocol::read::{PackageIdentity, PathPattern};

    use crate::archive::{ArchiveFormat, ArchiveLimits, read_archive};
    use crate::{
        DocumentationSelection, ExactPackageInput, ExactPackageLimits, PackageAnalyzer,
        PackageFileSelection, PackageImportRoot, PackageImportRootOrigin, PackageLanguage,
        PackageSource,
    };

    let entries: [(&str, &str); 9] = [
        (
            "beacon-1.0.0/beacon/__init__.pyi",
            "def start(port: int) -> None: ...\n",
        ),
        (
            "beacon-1.0.0/beacon/__init__.py",
            "def start(port):\n    \"\"\"Start serving on `port`.\"\"\"\n",
        ),
        (
            "beacon-1.0.0/beacon/__pycache__/cached.py",
            "def stale():\n    pass\n",
        ),
        (
            "beacon-1.0.0/tests/test_start.py",
            "def test_start():\n    pass\n",
        ),
        ("beacon-1.0.0/README.md", "# Beacon\n\nServes signals.\n"),
        ("beacon-1.0.0/CHANGELOG.md", "# Changes\n\n- 1.0.0\n"),
        ("beacon-1.0.0/docs/guide.md", "# Guide\n\nCall `start`.\n"),
        (
            "beacon-1.0.0/docs/internal/notes.md",
            "# Notes\n\nInternal.\n",
        ),
        (
            "beacon-1.0.0/pyproject.toml",
            "[build-system]\nbuild-backend = 'flit_core.buildapi'\nrequires = ['flit_core']\n[project]\nname = 'beacon'\n[tool.flit.module]\nname = 'beacon'\n",
        ),
    ];
    let mut builder = tar::Builder::new(Vec::new());
    for (path, text) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(u64::try_from(text.len()).expect("fixture size"));
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, path, text.as_bytes())
            .expect("a tar entry");
    }
    let tar = builder.into_inner().expect("a tar stream");
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(&tar).expect("a gzip stream");
    let archive = gzip.finish().expect("a gzip archive");
    let files = read_archive(
        &archive,
        ArchiveFormat::TarGzip,
        Some("beacon-1.0.0"),
        ArchiveLimits::default(),
    )
    .expect("a decoded archive");

    let documentation = DocumentationSelection::new(&DocumentationConfiguration::default())
        .expect("the documentation selection compiles");
    let selection = PackageFileSelection::new(
        PackageLanguage::Python,
        &[PathPattern("**/tests/**".to_owned())],
        documentation,
    )
    .expect("the exclude patterns compile");
    let selected = selection.select(files.files().keys());
    let names: Vec<&str> = selected.files().iter().map(|path| path.as_str()).collect();
    assert_eq!(
        names,
        [
            "README.md",
            "beacon/__init__.py",
            "beacon/__init__.pyi",
            "docs/guide.md",
            "docs/internal/notes.md",
        ]
    );

    let texts: Vec<(&rift_core::ProjectPath, &str)> = selected
        .files()
        .into_iter()
        .map(|path| {
            let bytes = &files.files()[path];
            (path, std::str::from_utf8(bytes).expect("UTF-8 fixture"))
        })
        .collect();
    let sources: Vec<PackageSource<'_>> = texts
        .iter()
        .map(|(path, text)| PackageSource::new(path, text))
        .collect();
    let package = PackageIdentity {
        manager: "pypi".to_owned(),
        registry: "pypi.org".to_owned(),
        name: "beacon".to_owned(),
        version: "1.0.0".to_owned(),
    };
    let owner = package.namespace().expect("fixture owner");
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: package.clone(),
        }),
        SourceKind::Authored,
    )
    .expect("origin");
    let language = ShippedLanguage::Python.language();
    let metadata_path = rift_core::ProjectPath::new("pyproject.toml").expect("metadata path");
    let metadata_text =
        std::str::from_utf8(&files.files()[&metadata_path]).expect("UTF-8 metadata");
    let metadata = [PackageSource::new(&metadata_path, metadata_text)];
    let roots = [PackageImportRoot::new(
        None,
        vec!["beacon".to_owned()],
        PackageImportRootOrigin::Flit,
    )
    .expect("the captured Flit module maps to the archive root")];
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &sources,
        ExactPackageLimits::new(16, 1 << 20),
    )
    .expect("bounded package input")
    .with_framework_context(&metadata, &[])
    .expect("captured package metadata")
    .with_import_roots(&roots)
    .expect("verified static import root");
    let analysis = PackageAnalyzer::analyze(input, 1).expect("the package analyzes");
    let publication = analysis.publication();

    let start = symbol_at(&analysis, "beacon/__init__.py", "start").expect("start joins");
    assert_eq!(
        start.symbol.as_str().to_owned(),
        "rift://symbol/python/beacon#start"
    );
    assert_eq!(
        binding_signature_displays(
            &analysis,
            symbol_at(&analysis, "beacon/__init__.pyi", "start").expect("stub binding"),
        ),
        ["def start(port: int) -> None:"]
    );
    assert_eq!(
        binding_signature_displays(&analysis, start),
        ["def start(port):"]
    );
    assert!(start.public);
    assert_eq!(
        symbol_at(&analysis, "beacon/__init__.pyi", "start")
            .expect("the stub source binding")
            .symbol,
        start.symbol
    );
    assert_unique_identities(&analysis);

    let documented: Vec<&str> = publication
        .documentation
        .sources
        .iter()
        .filter_map(|source| match &source.identity.source {
            rift_protocol::documentation::DocumentationSourceIdentity::Package { unit } => {
                Some(unit.as_str())
            }
            rift_protocol::documentation::DocumentationSourceIdentity::Project { .. } => None,
        })
        .collect();
    assert!(documented.iter().any(|unit| unit.ends_with("README.md")));
    assert!(
        documented
            .iter()
            .any(|unit| unit.ends_with("docs/guide.md"))
    );
    assert!(!documented.iter().any(|unit| unit.contains("CHANGELOG")));
    assert!(
        documented
            .iter()
            .any(|unit| unit.ends_with("docs/internal/notes.md"))
    );
}

#[test]
fn conditional_declaration_builds_keep_both_locations_of_the_holder() {
    let analysis = super::fixture::package_result_with_metadata(
        ShippedLanguage::TypeScript,
        vec![
            ("i.js", "export function open() {}"),
            ("i.cjs", "function open() { extra(); } function extra() {} module.exports = { open, extra };"),
            ("i.d.cts", "export interface Options { label: string }"),
            ("i.d.ts", "export interface Options { label: string }"),
        ],
        None,
        Some(("package.json",r#"{"name":"beacon","version":"1.0.0","exports":{".":{"types":"./i.d.cts","import":"./i.js","require":"./i.cjs"}}}"#)),
    ).expect("dual build");
    analysis
        .publication()
        .validate_facts()
        .expect("valid build locations");
    let holder = symbol_at(&analysis, "i.d.cts", "Options").expect("types condition");
    let other = symbol_at(&analysis, "i.d.ts", "Options").expect("additional location");
    assert_ne!(holder.unit, other.unit);
    assert_eq!(holder.symbol, other.symbol);
    assert_eq!(
        holder.symbol.as_str(),
        "rift://symbol/typescript/beacon#Options"
    );
    let extra = symbol_at(&analysis, "i.cjs", "extra").expect("unique implementation declaration");
    assert_eq!(extra.symbol.path().specifier(), "beacon/i.cjs");
    let secondary = symbol_at(&analysis, "i.cjs", "open").expect("secondary implementation");
    assert_eq!(secondary.symbol.path().specifier(), "beacon/i.cjs");
    assert!(
        analysis
            .publication()
            .edges
            .iter()
            .any(|edge| edge.from == secondary.symbol
                && edge.to == extra.symbol
                && edge.kinds.contains(&rift_protocol::read::EdgeKind::Calls))
    );
    let other_build = analysis
        .files()
        .iter()
        .find(|file| file.file().path().as_str() == "i.cjs")
        .expect("second build");
    assert!(
        other_build
            .file()
            .syntax()
            .symbols()
            .iter()
            .any(|symbol| symbol.qualified_name == "open")
    );
    assert_eq!(
        symbol_at(&analysis, "i.js", "open")
            .expect("import holder")
            .symbol
            .path()
            .specifier(),
        "beacon"
    );
}
