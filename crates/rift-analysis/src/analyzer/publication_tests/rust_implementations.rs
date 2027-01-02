//! Publication of Rust implementations written outside their type's module (#775).

use super::*;
use rift_provider::NormalizedTarget;
use rift_syntax::ShippedLanguage;

const ROOT: &str = "rift://symbol/rust/beacon";
const LIB: &str = "use std::fmt;\npub struct Version { pub major: u64 }\npub trait Parse { fn parse(text: &str) -> Self; }\npub fn leaf() {}\nmod display;\nmod parse;\nmod jobs;\n";
const DISPLAY: &str = "use crate::Version;\nuse core::fmt;\nimpl fmt::Display for Version { fn fmt(&self, _f: &mut fmt::Formatter) -> fmt::Result { self.helper(); Ok(()) } }\n";
const PARSE: &str = "use crate::{Parse, Version as Parsed};\nimpl Parse for Parsed { fn parse(_text: &str) -> Self { Parsed { major: 1 } } }\n";
const JOBS: &str = "use super::{leaf, Version};\nimpl Version { pub fn helper(&self) -> u64 { leaf(); self.major } }\n";

#[test]
fn function_pointer_implementations_establish_member_identities_and_complete_coverage() {
    for (parameters, self_type) in [
        ("<T>", "fn() -> T"),
        ("<A, T>", "fn(A) -> T"),
        ("", "unsafe fn()"),
        ("", "extern fn()"),
        ("", "extern \"C\" fn()"),
        ("", "unsafe extern fn()"),
        ("", "unsafe extern \"C\" fn()"),
    ] {
        assert_structural_implementation(parameters, self_type);
    }
}

#[test]
fn higher_ranked_function_pointer_implementations_resolve() {
    assert_structural_implementation("<T>", "for<'a> fn(&'a T)");
}

#[test]
fn raw_pointer_implementations_resolve() {
    assert_structural_implementation("<T>", "*const T");
    assert_structural_implementation("<T>", "*mut T");
}

#[test]
fn trait_object_implementations_resolve() {
    assert_structural_implementation("", "dyn A + B");
}

#[test]
fn never_implementations_resolve() {
    assert_structural_implementation("", "!");
}

fn assert_structural_implementation(parameters: &str, self_type: &str) {
    let output = if parameters.is_empty() { "()" } else { "T" };
    let source = format!(
        "pub trait A {{}} pub trait B {{}}\npub trait Out {{ type Output; fn helper(); fn check(); }}\nimpl{parameters} Out for {self_type} {{ type Output = {output}; fn helper() {{}} fn check() {{ Self::helper(); }} }}\n"
    );
    let analysis = fixture::package_result_with_metadata(
        ShippedLanguage::Rust,
        vec![("src/lib.rs", &source)],
        None,
        Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
    )
    .expect("library with a structural implementation");
    let publication = analysis.publication();
    let owner = self_type.split_whitespace().collect::<String>();
    for (kind, names) in [
        ("impl_item", vec![owner.clone()]),
        ("type_item", vec![owner.clone(), "Output".to_owned()]),
    ] {
        assert!(
            publication.declarations.iter().any(|declaration| {
                declaration.syntax_element_kind.as_deref() == Some(kind)
                    && SymbolAddress::parse(declaration.symbol.as_str())
                        .expect("published identity")
                        .path()
                        .declarations()
                        == names
            }),
            "{self_type}: {kind} has no established identity: {:?}",
            publication.warnings
        );
    }
    let member = |name| {
        publication
            .declarations
            .iter()
            .find(|declaration| {
                SymbolAddress::parse(declaration.symbol.as_str())
                    .expect("published identity")
                    .path()
                    .declarations()
                    == [owner.as_str(), name]
            })
            .expect("structural member identity")
            .symbol
            .as_str()
    };
    assert!(
        publication.edges.iter().any(|edge| {
            edge.kinds.contains(&EdgeKind::Calls)
                && edge.from.as_str() == member("check")
                && edge.to.as_str() == member("helper")
        }),
        "{self_type}: Self::helper() must resolve to the structural member"
    );
}

#[test]
fn implementations_are_contributions_of_the_imported_type() {
    let analysis = fixture::package_result_with_metadata(
        ShippedLanguage::Rust,
        vec![
            ("src/lib.rs", LIB),
            ("src/display.rs", DISPLAY),
            ("src/parse.rs", PARSE),
            ("src/jobs.rs", JOBS),
        ],
        None,
        Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
    )
    .expect("captured Rust package");
    let publication = analysis.publication();
    for identity in publication
        .objects
        .iter()
        .filter_map(|object| object.fqdn.as_ref())
        .map(rift_protocol::read::SymbolAddress::as_str)
        .chain(
            publication
                .edges
                .iter()
                .flat_map(|edge| [edge.from.as_str(), edge.to.as_str()]),
        )
    {
        for moved in ["/display#Version", "/parse#Parsed", "/jobs#Version"] {
            assert!(
                !identity.contains(moved),
                "module-local identity {identity}"
            );
        }
    }
    let version = format!("{ROOT}#Version");
    let units = publication
        .declarations
        .iter()
        .filter(|declaration| declaration.symbol.as_str() == version)
        .map(|declaration| {
            declaration
                .unit
                .as_str()
                .rsplit('/')
                .next()
                .expect("file")
                .to_owned()
        })
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        units,
        ["display.rs", "jobs.rs", "lib.rs", "parse.rs"]
            .map(str::to_owned)
            .into(),
        "the type and its implementations are contributions of one symbol"
    );
    let edge = |kind: EdgeKind, from: &str, to: &str| {
        publication.edges.iter().any(|edge| {
            edge.kinds.contains(&kind)
                && edge.from.as_str() == format!("{ROOT}#{from}")
                && edge.to.as_str() == format!("{ROOT}#{to}")
        })
    };
    assert!(
        publication.edges.iter().all(|edge| {
            !edge.kinds.contains(&EdgeKind::Contains)
                || edge.to.as_str() != version
                || edge.from.as_str() == ROOT
        }),
        "a module that holds an implementation does not contain its type"
    );
    assert!(
        publication.edges.iter().any(|edge| {
            edge.kinds.contains(&EdgeKind::Imports)
                && edge.from.as_str() == format!("{ROOT}/display")
                && edge.to.as_str().ends_with("/core/fmt")
        }),
        "an import belongs to the module of its file"
    );
    for (kind, from, to) in [
        (EdgeKind::Contains, "Version", "Version/major"),
        (EdgeKind::Contains, "Version", "Version/helper"),
        (EdgeKind::Contains, "Version", "Version/fmt"),
        (EdgeKind::Contains, "Version", "Version/parse"),
        (EdgeKind::Implements, "Version", "Parse"),
        (EdgeKind::Overrides, "Version/parse", "Parse/parse"),
        (EdgeKind::Calls, "Version/helper", "leaf"),
        (EdgeKind::Calls, "Version/fmt", "Version/helper"),
        (EdgeKind::Reads, "Version/helper", "Version/major"),
    ] {
        assert!(edge(kind, from, to), "{kind:?} {from} -> {to}");
    }
}

/// A module that reexports a type and implements it publishes the alias beside the type's
/// contributions, and every declaration once.
#[test]
fn a_reexporting_module_that_implements_the_type_publishes_both_symbols() {
    for facade in [
        "pub use crate::task::Task;\nimpl Task { pub fn start(&self) -> u64 { self.major } }\n",
        "impl Task { pub fn start(&self) -> u64 { self.major } }\npub use crate::task::Task;\n",
    ] {
        let analysis = fixture::package_result_with_metadata(
            ShippedLanguage::Rust,
            vec![
                ("src/lib.rs", "pub mod facade;\npub mod task;\n"),
                ("src/task.rs", "pub struct Task { pub major: u64 }\n"),
                ("src/facade.rs", facade),
            ],
            None,
            Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
        )
        .unwrap_or_else(|error| panic!("{facade}: {error:?}"));
        let publication = analysis.publication();
        let declared = publication
            .declarations
            .iter()
            .map(|declaration| {
                let unit = declaration.unit.as_str().rsplit('/').next().expect("file");
                let symbol = declaration.symbol.as_str();
                (
                    symbol.strip_prefix(ROOT).unwrap_or(symbol).to_owned(),
                    unit.to_owned(),
                )
            })
            .collect::<Vec<_>>();
        for (symbol, unit) in [
            ("/task#Task", "task.rs"),
            ("/task#Task", "facade.rs"),
            ("/task#Task/start", "facade.rs"),
            ("/facade#Task", "facade.rs"),
        ] {
            assert_eq!(
                declared
                    .iter()
                    .filter(|(found, file)| found == symbol && file == unit)
                    .count(),
                1,
                "{facade}: {symbol} in {unit}: {declared:?}"
            );
        }
        for (kind, from, to) in [
            (EdgeKind::Aliases, "facade#Task", "task#Task"),
            (EdgeKind::Contains, "task#Task", "task#Task/start"),
            (EdgeKind::Reads, "task#Task/start", "task#Task/major"),
        ] {
            assert!(
                publication.edges.iter().any(|edge| {
                    edge.kinds.contains(&kind)
                        && edge.from.as_str() == format!("{ROOT}/{from}")
                        && edge.to.as_str() == format!("{ROOT}/{to}")
                }),
                "{facade}: {kind:?} {from} -> {to}"
            );
        }
    }
}

/// Where a symbol's definition is read from: its published object and its document.
struct Defined<'case> {
    symbol: &'case str,
    kind: &'case str,
    name: &'case str,
    visibility: &'case str,
    document: &'case str,
}

/// The fields of a symbol come from the declaration that defines it, whichever file the
/// provider reads first (#1025).
#[test]
fn a_symbol_reads_as_its_definition_in_every_file_order() {
    let task = |source, kind| (source, kind, "pub", "task.rs");
    for ((definition, kind, visibility, document), implementation) in [
        (
            task("/// The type.\npub struct Task;\n", "struct"),
            "pub use crate::task::Task;\n/// The block.\nimpl Task { pub fn start() {} }\n",
        ),
        (
            task("/// The type.\npub enum Task { One }\n", "enum"),
            "use crate::task::Task;\n/// The block.\nimpl Clone for Task { fn clone(&self) -> Self { Task::One } }\n",
        ),
        (
            task("/// The type.\npub struct Task<T>(pub T);\n", "struct"),
            "use crate::task::Task;\n/// The block.\nimpl<T: Copy> Task<T> { pub fn start(&self) -> T { self.0 } }\n",
        ),
        (
            task(
                "/// The type.\npub union Task { pub one: u8 }\n",
                "union_item",
            ),
            "/// The block.\nimpl crate::task::Task { pub fn start() {} }\n",
        ),
        (
            task("/// The type.\npub struct Task;\n", "struct"),
            "pub mod inner { use crate::task::Task; /// The block.\nimpl Task { pub fn start() {} } }\n",
        ),
        (
            task(
                "/// The type.\n#[cfg(unix)]\npub struct Task;\n/// The type.\n#[cfg(not(unix))]\npub struct Task;\n",
                "struct",
            ),
            "use crate::task::Task;\n/// The block.\nimpl Task { pub fn start() {} }\n",
        ),
        (
            task(
                "impl Task { pub fn stop() {} }\n/// The type.\npub struct Task;\n",
                "struct",
            ),
            "use crate::task::Task;\nimpl Task { pub fn start() {} }\nimpl Drop for Task { fn drop(&mut self) {} }\n",
        ),
        (
            (
                "/// The type.\npub(crate) struct Task;\n",
                "struct",
                "pub(crate)",
                "",
            ),
            "use crate::task::Task;\n/// The block.\nimpl Task { pub fn start() {} }\n",
        ),
    ] {
        for module in ["facade", "zfacade"] {
            let defined = Defined {
                symbol: "/task#Task",
                kind,
                name: "Task",
                visibility,
                document,
            };
            assert_defined(&[("task", definition), (module, implementation)], &defined);
        }
    }
}

/// Both declarations can be read independently in either file order.
#[test]
fn a_field_and_a_method_of_one_path_have_separate_addresses() {
    for module in ["facade", "zfacade"] {
        assert_defined(
            &[
                ("task", "pub struct Task { pub size: u8 }\n"),
                (
                    module,
                    "use crate::task::Task;\nimpl Task { pub(crate) fn size(&self) -> u8 { 1 } }\n",
                ),
            ],
            &Defined {
                symbol: "/task#Task/size@field",
                kind: "field_declaration",
                name: "size",
                visibility: "pub",
                document: "task.rs",
            },
        );
    }
}

/// A member several implementations declare reads from the file that defines the type.
#[test]
fn a_member_of_several_implementations_reads_from_the_file_of_its_type() {
    for module in ["facade", "zfacade"] {
        assert_defined(
            &[
                (
                    "task",
                    "pub struct Task;\nimpl Task { /// The type.\npub(crate) fn size(&self) -> u8 { 1 } }\n",
                ),
                (
                    module,
                    "use crate::task::Task;\nimpl Task { /// The block.\npub fn size(&self) -> u16 { 1 } }\n",
                ),
            ],
            &Defined {
                symbol: "/task#Task/size",
                kind: "function",
                name: "size",
                visibility: "pub(crate)",
                document: &format!("{module}.rs"),
            },
        );
    }
}

fn assert_defined(modules: &[(&str, &str)], defined: &Defined<'_>) {
    let root = modules
        .iter()
        .flat_map(|(module, _)| ["pub mod ", module, ";\n"])
        .collect::<String>();
    let paths = modules
        .iter()
        .map(|(module, _)| format!("src/{module}.rs"))
        .collect::<Vec<_>>();
    let files = std::iter::once(("src/lib.rs", root.as_str()))
        .chain(
            paths
                .iter()
                .zip(modules)
                .map(|(path, (_, text))| (path.as_str(), *text)),
        )
        .collect::<Vec<_>>();
    let analysis = fixture::package_result_with_metadata(
        ShippedLanguage::Rust,
        files,
        None,
        Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
    )
    .unwrap_or_else(|error| panic!("{modules:?}: {error:?}"));
    let publication = analysis.publication();
    let id = format!("{ROOT}{}", defined.symbol);
    let container = defined
        .symbol
        .rsplit_once('/')
        .filter(|(container, _)| container.ends_with("#Task"))
        .map(|(container, _)| format!("{ROOT}{container}"));
    let object = publication
        .objects
        .iter()
        .find(|object| object.fqdn.as_ref().is_some_and(|held| held.as_str() == id))
        .unwrap_or_else(|| panic!("{modules:?}: {id}"));
    assert_eq!(
        (
            object.kind.0.as_str(),
            object.name.as_str(),
            object.visibility.as_deref(),
            object.container.as_ref().map(SymbolAddress::as_str),
        ),
        (
            defined.kind,
            defined.name,
            Some(defined.visibility),
            container.as_deref(),
        ),
        "{modules:?}"
    );
    if let Some(documentation) = object.documentation.first() {
        assert_eq!(documentation.text, "The type.", "{modules:?}");
    }
    if defined.symbol == "/task#Task" {
        let first = publication
            .declarations
            .iter()
            .find(|row| row.symbol.as_str() == id)
            .expect("type");
        assert!(first.unit.as_str().ends_with("/task.rs"), "{modules:?}");
        assert_ne!(first.syntax_element_kind.as_deref(), Some("impl_item"));
    }
    let document = publication
        .documents
        .iter()
        .find(|document| document.identity == id)
        .map_or("", |document| {
            document.unit.as_str().rsplit('/').next().expect("file")
        });
    assert_eq!(document, defined.document, "{modules:?}");
}

#[test]
fn supported_rust_forms_keep_their_neighboring_package_calls() {
    const PREFIX: &str = "pub struct U; impl U { pub fn k(&self) -> Result<u32, u32> { Ok(1) } } pub struct Held { a: u8, b: u8 } pub fn leaf() {}";
    const AFTER: &str = "pub fn after(u: U) -> Result<u32,u32> { leaf(); u.k() }";
    for (body, leaf_calls, foreign) in [
        (
            "pub fn run(u: U) -> Result<u32,u32> { leaf(); try!(u.k()); u.k() }",
            1,
            false,
        ),
        (
            "pub fn run(u: U, held: Held) { leaf(); let Held { a, #[cfg(all())] b } = held; let _ = u.k(); }",
            1,
            false,
        ),
        (
            "pub fn run(u: U) { leaf(); { let Held { a, #[cfg(all())] b } = Held { a: 1, b: 2 }; leaf(); } let _ = u.k(); }",
            2,
            false,
        ),
        (
            "unsafe extern \"C\" { pub type Opaque; fn f(); } pub fn run(u: U) { leaf(); unsafe { f(); } let _ = u.k(); }",
            1,
            true,
        ),
    ] {
        let source = format!("{PREFIX}\n{body}\n{AFTER}");
        let analysis = fixture::package_result_with_metadata(
            ShippedLanguage::Rust,
            vec![("src/lib.rs", &source)],
            None,
            Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
        )
        .expect("Rust package");
        let publication = analysis.publication();
        let count = |caller: &str, callee: &str| {
            publication
                .edges
                .iter()
                .filter(|edge| {
                    edge.kinds.contains(&EdgeKind::Calls)
                        && edge.from.as_str().ends_with(caller)
                        && edge.to.as_str().ends_with(callee)
                })
                .count()
        };
        assert_eq!(count("#run", "#leaf"), leaf_calls, "{body}");
        assert_eq!(count("#run", "#U/k"), 1, "{body}");
        assert_eq!(count("#after", "#leaf"), 1, "{body}");
        assert_eq!(count("#after", "#U/k"), 1, "{body}");
        assert_eq!(count("#run", "#f"), usize::from(foreign), "{body}");
    }
}

#[test]
fn a_foreign_type_defines_its_cross_module_implementation_identity() {
    let analysis = fixture::package_result_with_metadata(
        ShippedLanguage::Rust,
        vec![
            ("src/lib.rs", "pub mod task; pub mod facade;\n"),
            (
                "src/task.rs",
                "unsafe extern \"C\" {\n    /// The type.\n    pub type Task;\n    pub static LIMIT: u32;\n    pub fn external();\n}\n",
            ),
            (
                "src/facade.rs",
                "use crate::task::Task;\n/// The implementation.\nimpl Task { pub fn start() {} }\n",
            ),
        ],
        None,
        Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
    )
    .expect("Rust package with a foreign type and an implementation");
    let publication = analysis.publication();
    for (name, expected_kind) in [
        ("task#Task", "extern_type"),
        ("task#LIMIT", "static"),
        ("task#external", "function"),
        ("task#Task/start", "function"),
    ] {
        let id = format!("{ROOT}/{name}");
        let object = publication
            .objects
            .iter()
            .find(|item| {
                item.fqdn
                    .as_ref()
                    .is_some_and(|symbol| symbol.as_str() == id)
            })
            .unwrap_or_else(|| panic!("missing published object {name}"));
        assert_eq!(object.kind.0, expected_kind, "{name}");
    }
    let type_id = format!("{ROOT}/task#Task");
    let owners = publication
        .declarations
        .iter()
        .filter(|item| item.symbol.as_str() == type_id)
        .map(|item| {
            (
                item.unit.as_str().rsplit('/').next(),
                item.syntax_element_kind.as_deref(),
            )
        })
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        owners,
        [
            (Some("task.rs"), Some("extern_type_item")),
            (Some("facade.rs"), Some("impl_item")),
        ]
        .into()
    );
    assert!(publication.documents.iter().any(|document| {
        document.identity == type_id && document.unit.as_str().ends_with("task.rs")
    }));
}

#[test]
fn calls_on_disjoint_implementations_name_their_own_method_contribution() {
    use rift_core::{DeclarationBinding, ReferenceRole};
    let source = "pub struct Slot<T>(T);
impl Slot<u8> { pub fn written(&self) -> u8 { 1 } pub fn preserved(&self) {} }
impl Slot<u16> { pub fn written(&self) -> u8 { 2 } }
pub fn read(left: Slot<u8>, right: Slot<u16>) { left.written(); right.written(); left.preserved(); }";
    let analysis = fixture::package_result_with_metadata(
        ShippedLanguage::Rust,
        vec![("src/lib.rs", source)],
        None,
        Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
    )
    .expect("Rust package");
    let publication = analysis.publication();
    for identity in publication
        .objects
        .iter()
        .filter_map(|object| object.fqdn.as_ref())
        .map(SymbolAddress::as_str)
        .chain(
            publication
                .declarations
                .iter()
                .map(|declaration| declaration.symbol.as_str()),
        )
        .chain(
            publication
                .edges
                .iter()
                .flat_map(|edge| [edge.from.as_str(), edge.to.as_str()]),
        )
    {
        assert!(
            !identity.contains('<') && !identity.contains("%3C"),
            "{identity}"
        );
    }
    for (symbol, count) in [("Slot/written", 2), ("Slot", 3), ("Slot/preserved", 1)] {
        assert_eq!(
            publication
                .declarations
                .iter()
                .filter(|declaration| declaration.symbol.as_str() == format!("{ROOT}#{symbol}"))
                .count(),
            count,
            "{symbol}"
        );
    }
    assert_selected_contributions(publication, source);
    let (_, _, semantics, _) = analysis.into_parts();
    let written = |binding: &DeclarationBinding| {
        let range = binding.range();
        &source[offset_in(range.start())..offset_in(range.end())]
    };
    for (site, member, declaration) in [
        (
            "left.written",
            "written",
            "pub fn written(&self) -> u8 { 1 }",
        ),
        (
            "right.written",
            "written",
            "pub fn written(&self) -> u8 { 2 }",
        ),
        ("left.preserved", "preserved", "pub fn preserved(&self) {}"),
    ] {
        let found = semantics
            .static_occurrences()
            .filter(|edge| {
                edge.role == ReferenceRole::Call
                    && &source[offset_in(edge.callee_range.start)..offset_in(edge.callee_range.end)]
                        == site
            })
            .collect::<Vec<_>>();
        let [edge] = found.as_slice() else {
            panic!(
                "expected one call of {site}, got {found:?}; all {:?}",
                semantics
                    .static_occurrences()
                    .map(|edge| (edge.role, written(&edge.binding), &edge.target))
                    .collect::<Vec<_>>()
            );
        };
        assert!(
            matches!(&edge.target, NormalizedTarget::Symbol(id) if id.as_str() == format!("{ROOT}#Slot/{member}"))
        );
        assert_eq!(
            written(edge.target_binding.as_ref().expect("physical target")),
            declaration
        );
    }
}

/// Each published call names the contribution of the implementation its receiver type selects.
fn assert_selected_contributions(publication: &PackagePublication, source: &str) {
    for (site, member, declaration) in [
        (
            "left.written()",
            "written",
            "pub fn written(&self) -> u8 { 1 }",
        ),
        (
            "right.written()",
            "written",
            "pub fn written(&self) -> u8 { 2 }",
        ),
        (
            "left.preserved()",
            "preserved",
            "pub fn preserved(&self) {}",
        ),
    ] {
        let identity = format!("{ROOT}#Slot/{member}");
        let start = u64::try_from(source.find(declaration).expect("declaration"))
            .expect("declaration offset");
        let end = start + u64::try_from(declaration.len()).expect("declaration length");
        let declared = publication
            .declarations
            .iter()
            .find(|row| row.symbol.as_str() == identity && row.range.start == start)
            .unwrap_or_else(|| {
                panic!(
                    "missing {identity} at {start}; all {:?}",
                    publication
                        .declarations
                        .iter()
                        .filter(|row| row.symbol.as_str() == identity)
                        .collect::<Vec<_>>()
                )
            });
        assert_eq!(declared.source, declaration);
        assert_eq!(declared.range.end, end);
        let call = u64::try_from(source.find(site).expect("call site")).expect("call offset");
        let call_end = call + u64::try_from(site.len()).expect("call length");
        let calls = publication
            .edges
            .iter()
            .filter(|edge| {
                edge.kinds == [EdgeKind::Calls]
                    && edge.occurrence.as_ref().is_some_and(|occurrence| {
                        occurrence.unit == declared.unit
                            && call <= occurrence.range.start
                            && occurrence.range.end <= call_end
                    })
            })
            .collect::<Vec<_>>();
        let [edge] = calls.as_slice() else {
            panic!("one published call of {site}: {calls:?}")
        };
        assert_eq!(edge.to, declared.symbol, "{site}");
        let target = edge.target_source.as_ref().expect("selected contribution");
        assert_eq!(target.unit, declared.unit, "{site}");
        assert_eq!(target.range, declared.range, "{site}");
    }
}

#[test]
fn disjoint_implementation_calls_with_unknown_or_overlapping_arguments_stay_unresolved() {
    use rift_core::ReferenceRole;
    for (implementations, body, site) in [
        (
            "impl Slot<u8> { pub fn written(&self) {} } impl Slot<u16> { pub fn written(&self) {} }",
            "pub fn read(left: Slot<u8>) { Slot::written(&left); }",
            "Slot::written",
        ),
        (
            "impl Slot<u8> { pub fn written(&self) {} } impl Slot<u16> { pub fn written(&self) {} }",
            "fn make() -> Slot<u8> { loop {} } pub fn read() { let x = make(); x.written(); }",
            "x.written",
        ),
        (
            "impl Slot<u8> { pub fn written(&self) {} } impl Slot<u16> { pub fn written(&self) {} }",
            "pub fn read<T>(s: Slot<T>) { s.written(); }",
            "s.written",
        ),
        (
            "impl Slot<u8> { pub fn written(&self) {} } impl Slot<u16> { pub fn written(&self) {} }",
            "pub fn read(s: Slot<_>) { s.written(); }",
            "s.written",
        ),
        (
            "impl<T> Slot<T> { pub fn written(&self) {} } impl Slot<u8> { pub fn written(&self) {} }",
            "pub fn read(s: Slot<u8>) { s.written(); }",
            "s.written",
        ),
        (
            "impl<T> Slot<Vec<T>> { pub fn written(&self) {} } impl Slot<Vec<u8>> { pub fn written(&self) {} }",
            "pub fn read(s: Slot<Vec<u8>>) { s.written(); }",
            "s.written",
        ),
        (
            "impl<T> Slot<Vec<T>> { pub fn written(&self) {} } impl Slot<u8> { pub fn written(&self) {} }",
            "pub fn read<T>(s: Slot<Vec<T>>) { s.written(); }",
            "s.written",
        ),
        (
            "type Pair<X> = (X, X); impl Slot<(u8, u8)> { pub fn written(&self) {} } impl Slot<u16> { pub fn written(&self) {} }",
            "pub fn read(s: Slot<Pair<u8>>) { s.written(); }",
            "s.written",
        ),
        (
            "type Byte<X> = u8; impl Slot<u8> { pub fn written(&self) {} } impl Slot<u16> { pub fn written(&self) {} }",
            "pub fn read(s: Slot<Byte<u16>>) { s.written(); }",
            "s.written",
        ),
        (
            "impl<T> Slot<[T; 4]> { pub fn written(&self) {} } impl Slot<[u8; 4]> { pub fn written(&self) {} }",
            "pub fn read(s: Slot<[u8; 4]>) { s.written(); }",
            "s.written",
        ),
        (
            "impl<T> Slot<*const T> { pub fn written(&self) {} } impl Slot<*const u8> { pub fn written(&self) {} }",
            "pub fn read(s: Slot<*const u8>) { s.written(); }",
            "s.written",
        ),
        (
            "type Byte = Other; type Other = Byte; impl Slot<u8> { pub fn written(&self) {} } impl Slot<u16> { pub fn written(&self) {} }",
            "pub fn read(s: Slot<Byte>) { s.written(); }",
            "s.written",
        ),
    ] {
        let source = format!("pub struct Slot<T>(T); {implementations} {body}");
        let analysis = fixture::package_result_with_metadata(
            ShippedLanguage::Rust,
            vec![("src/lib.rs", &source)],
            None,
            Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
        )
        .expect("Rust package");
        let (_, _, semantics, _) = analysis.into_parts();
        assert!(
            !semantics.static_occurrences().any(|edge| {
                edge.role == ReferenceRole::Call
                    && &source[offset_in(edge.callee_range.start)..offset_in(edge.callee_range.end)]
                        == site
            }),
            "{source}: {site} must stay unresolved"
        );
    }
}

#[test]
fn disjoint_implementation_contributions_use_lifetimes_declarations_and_spaced_arguments() {
    use rift_core::ReferenceRole;
    for (source, site, declaration) in [
        (
            "pub struct R<'a, T>(&'a T); impl<'a> R<'a, u8> { pub fn get(&self) -> u8 { 1 } } impl<'a> R<'a, u16> { pub fn get(&self) -> u8 { 2 } } pub fn read(r: R<'_, u8>) { r.get(); }",
            "r.get",
            "pub fn get(&self) -> u8 { 1 }",
        ),
        (
            "pub mod slot { pub struct Slot<T>(T); pub struct Inner; impl Slot<Inner> { pub fn get(&self) -> u8 { 1 } } impl Slot<u16> { pub fn get(&self) -> u8 { 2 } } } use slot::{Slot, Inner}; pub fn read(x: Slot<Inner>) { x.get(); }",
            "x.get",
            "pub fn get(&self) -> u8 { 1 }",
        ),
        (
            "pub mod slot { pub struct Slot<T>(T); pub struct Inner; } impl slot::Slot<slot::Inner> { pub fn get(&self) -> u8 { 1 } } impl slot::Slot<u16> { pub fn get(&self) -> u8 { 2 } } use slot::{Slot, Inner}; pub fn read(x: Slot<Inner>) { x.get(); }",
            "x.get",
            "pub fn get(&self) -> u8 { 1 }",
        ),
        (
            "pub struct W<T>(T); impl W<u8> { pub fn get(&self) -> u8 { 1 } } impl W<u16> { pub fn get(&self) -> u8 { 2 } } pub fn read(x: W <u8>) { x.get(); }",
            "x.get",
            "pub fn get(&self) -> u8 { 1 }",
        ),
        (
            "pub struct W<T>(T); impl W<u8> { pub fn get(&self) -> u8 { 1 } pub fn read(&self) { self.get(); Self::get(self); } } impl W<u16> { pub fn get(&self) -> u8 { 2 } }",
            "self.get",
            "pub fn get(&self) -> u8 { 1 }",
        ),
        (
            "pub struct W<T>(T); impl W<u8> { pub fn get(&self) -> u8 { 1 } pub fn read(&self) { self.get(); Self::get(self); } } impl W<u16> { pub fn get(&self) -> u8 { 2 } }",
            "Self::get",
            "pub fn get(&self) -> u8 { 1 }",
        ),
        (
            "pub struct W<T>(T); impl W<u8> { pub fn get() -> u8 { 1 } } impl W<u16> { pub fn get() -> u8 { 2 } } pub fn read() { <W<u8>>::get(); }",
            "<W<u8>>::get",
            "pub fn get() -> u8 { 1 }",
        ),
        (
            "pub struct Pair<A, B>(A, B); impl<T> Pair<u8, T> { pub fn get(&self) -> u8 { 1 } } impl<T> Pair<u16, T> { pub fn get(&self) -> u8 { 2 } } pub fn read(x: Pair<u8, u32>) { x.get(); }",
            "x.get",
            "pub fn get(&self) -> u8 { 1 }",
        ),
        (
            "pub struct W<T>(T); impl W<Vec<u8>> { pub fn get(&self) -> u8 { 1 } } impl W<Vec<u16>> { pub fn get(&self) -> u8 { 2 } } pub fn read(x: W<Vec<u8>>) { x.get(); }",
            "x.get",
            "pub fn get(&self) -> u8 { 1 }",
        ),
    ] {
        let analysis = fixture::package_result_with_metadata(
            ShippedLanguage::Rust,
            vec![("src/lib.rs", source)],
            None,
            Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
        )
        .expect("Rust package");
        let (_, _, semantics, _) = analysis.into_parts();
        let written = |binding: &rift_core::DeclarationBinding| {
            let range = binding.range();
            &source[offset_in(range.start())..offset_in(range.end())]
        };
        let found = semantics
            .static_occurrences()
            .filter(|edge| {
                edge.role == ReferenceRole::Call
                    && &source[offset_in(edge.callee_range.start)..offset_in(edge.callee_range.end)]
                        == site
            })
            .collect::<Vec<_>>();
        let [edge] = found.as_slice() else {
            panic!(
                "{source}: expected one call of {site}, got {found:?}; all {:?}",
                semantics
                    .static_occurrences()
                    .map(|edge| (edge.role, written(&edge.binding), &edge.target))
                    .collect::<Vec<_>>()
            );
        };
        assert_eq!(
            written(edge.target_binding.as_ref().expect("physical target")),
            declaration,
            "{source}"
        );
    }
}

fn assert_argument_contribution(source: &str, site: &str, declaration: &str) {
    let analysis = fixture::package_result_with_metadata(
        ShippedLanguage::Rust,
        vec![("src/lib.rs", source)],
        None,
        Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
    )
    .expect("Rust package");
    let publication = analysis.publication();
    let methods = publication
        .declarations
        .iter()
        .filter(|row| row.symbol.as_str() == format!("{ROOT}#Slot/get"))
        .collect::<Vec<_>>();
    assert_eq!(methods.len(), 2);
    let selected = methods
        .iter()
        .find(|row| row.source == declaration)
        .expect("matching method");
    let start = u64::try_from(source.find(site).expect("call")).expect("call offset");
    let end = start + u64::try_from(site.len()).expect("call length");
    let calls = publication
        .edges
        .iter()
        .filter(|edge| {
            edge.kinds == [EdgeKind::Calls]
                && edge.occurrence.as_ref().is_some_and(|occurrence| {
                    occurrence.unit == selected.unit
                        && start <= occurrence.range.start
                        && occurrence.range.end <= end
                })
        })
        .collect::<Vec<_>>();
    let [edge] = calls.as_slice() else {
        panic!("one published call of {site}: {calls:?}")
    };
    assert_eq!(edge.to, selected.symbol);
    let target = edge.target_source.as_ref().expect("selected contribution");
    assert_eq!(target.unit, selected.unit);
    assert_eq!(target.range, selected.range);
    for other in methods.iter().filter(|row| row.range != selected.range) {
        assert!(
            !publication
                .edges
                .iter()
                .any(|edge| edge.kinds == [EdgeKind::Calls]
                    && edge
                        .target_source
                        .as_ref()
                        .is_some_and(|contribution| contribution.unit == other.unit
                            && contribution.range == other.range)),
            "non-matching contribution receives no calls"
        );
    }
}

#[test]
fn argument_contribution_nested_type_parameter() {
    assert_argument_contribution(
        "pub struct Slot<T>(T); impl<T> Slot<Vec<T>> { pub fn get(&self) -> u8 { 1 } } impl Slot<u16> { pub fn get(&self) -> u8 { 2 } } pub fn read(x: Slot<Vec<u8>>) { x.get(); }",
        "x.get()",
        "pub fn get(&self) -> u8 { 1 }",
    );
}

#[test]
fn argument_contribution_type_alias() {
    assert_argument_contribution(
        "pub struct Slot<T>(T); type Byte = u8; impl Slot<u8> { pub fn get(&self) -> u8 { 1 } } impl Slot<u16> { pub fn get(&self) -> u8 { 2 } } pub fn read(x: Slot<Byte>) { x.get(); }",
        "x.get()",
        "pub fn get(&self) -> u8 { 1 }",
    );
}

#[test]
fn argument_contribution_self_typed_receiver() {
    assert_argument_contribution(
        "pub struct Slot<T>(T); impl Slot<u8> { pub fn get(&self) -> u8 { 1 } pub fn read(x: &Self) { x.get(); } } impl Slot<u16> { pub fn get(&self) -> u8 { 2 } }",
        "x.get()",
        "pub fn get(&self) -> u8 { 1 }",
    );
}

#[test]
fn argument_contribution_extern_crate_turbofish() {
    assert_argument_contribution(
        "extern crate self as facade; pub struct Slot<T>(T); impl Slot<u8> { pub fn get() -> u8 { 1 } } impl Slot<u16> { pub fn get() -> u8 { 2 } } pub fn read() { facade::Slot::<u8>::get(); }",
        "facade::Slot::<u8>::get()",
        "pub fn get() -> u8 { 1 }",
    );
}

#[test]
fn argument_contribution_nested_bindings_are_consistent() {
    for (argument, declaration) in [
        ("(Vec<u8>, Vec<u8>)", "pub fn get(&self) -> u8 { 1 }"),
        ("(u8, u16)", "pub fn get(&self) -> u8 { 2 }"),
    ] {
        let source = format!(
            "pub struct Slot<T>(T); impl<T> Slot<(T, T)> {{ pub fn get(&self) -> u8 {{ 1 }} }} impl Slot<(u8, u16)> {{ pub fn get(&self) -> u8 {{ 2 }} }} pub fn read(x: Slot<{argument}>) {{ x.get(); }}"
        );
        assert_argument_contribution(&source, "x.get()", declaration);
    }
}

#[test]
fn argument_contribution_aliases_use_their_declaration_scope() {
    assert_argument_contribution(
        "pub struct Slot<T>(T); mod types { type Inner = u8; pub type Byte = Inner; } use types::Byte; type Inner = u16; impl Slot<u8> { pub fn get(&self) -> u8 { 1 } } impl Slot<u16> { pub fn get(&self) -> u8 { 2 } } pub fn read(x: Slot<Byte>) { x.get(); }",
        "x.get()",
        "pub fn get(&self) -> u8 { 1 }",
    );
}

#[test]
fn argument_contribution_generic_impl_alias_stays_unresolved() {
    let source = "pub struct Slot<T>(T); type Pair<X> = (X, u8); impl Slot<Pair<u16>> { pub fn get(&self) -> u8 { 1 } } impl Slot<u32> { pub fn get(&self) -> u8 { 2 } } pub fn read(x: Slot<(u8, u8)>) { x.get(); }";
    let analysis = fixture::package_result_with_metadata(
        ShippedLanguage::Rust,
        vec![("src/lib.rs", source)],
        None,
        Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
    )
    .expect("Rust package");
    let publication = analysis.publication();
    assert_eq!(
        publication
            .declarations
            .iter()
            .filter(|row| row.symbol.as_str() == format!("{ROOT}#Slot/get"))
            .count(),
        2,
    );
    assert!(
        !publication
            .edges
            .iter()
            .any(|edge| edge.kinds == [EdgeKind::Calls]),
        "a generic impl alias must not select either contribution"
    );
}

#[test]
fn blanket_implementations_with_different_bounds_own_separate_members() {
    let source = r"
pub trait Say<K> { fn say(&self); }
impl<T: Clone> Say<u8> for T { fn say(&self) {} }
impl<T> Say<u16> for T where T: std::fmt::Debug { fn say(&self) {} }
";
    assert_implementation_owners(source, 2, false);
}

#[test]
fn separate_foreign_applications_keep_local_implementations_on_the_type() {
    assert_implementation_owners(
        r"
pub trait Say<K = ()> { fn say(&self); }
impl Say for Vec</* first */ u8> { fn say(&self) {} }
impl Say for Vec<u16> { fn say(&self) {} }
impl Say<u8> for Vec<u8> { fn say(&self) {} }
impl Say<u16> for Vec<u8> { fn say(&self) {} }
",
        4,
        false,
    );
    assert_implementation_owners(
        r"
pub struct Local<T>(T);
pub trait Say { fn say(&self); }
impl Say for Local<u8> { fn say(&self) {} }
impl Say for Local<u16> { fn say(&self) {} }
",
        1,
        true,
    );
}

fn assert_implementation_owners(source: &str, count: usize, local: bool) {
    let analysis = fixture::package_result_with_metadata(
        ShippedLanguage::Rust,
        vec![("src/lib.rs", source)],
        None,
        Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
    )
    .expect("library with disjoint implementations");
    let publication = analysis.publication();
    let owners = publication
        .declarations
        .iter()
        .filter(|row| row.syntax_element_kind.as_deref() == Some("impl_item"))
        .map(|row| row.symbol.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(owners.len(), count);
    for owner in owners {
        if local {
            assert_eq!(owner, format!("{ROOT}#Local"));
        }
        let member = format!("{owner}/say");
        let has = |kind, from: &str, to: &str| {
            publication.edges.iter().any(|edge| {
                edge.kinds.contains(&kind) && edge.from.as_str() == from && edge.to.as_str() == to
            })
        };
        assert!(has(EdgeKind::Implements, owner, &format!("{ROOT}#Say")));
        assert!(has(EdgeKind::Contains, owner, &member));
        assert!(has(
            EdgeKind::Overrides,
            &member,
            &format!("{ROOT}#Say/say")
        ));
    }
}

#[test]
fn conditional_type_and_document_start_with_the_public_definition() {
    for (public, restricted) in [("zunix.rs", "awin.rs"), ("aunix.rs", "zwin.rs")] {
        let root = format!(
            "#[cfg(unix)] #[path = \"{public}\"] pub mod imp;\n#[cfg(windows)] #[path = \"{restricted}\"] pub mod imp;"
        );
        let analysis = fixture::package_result_with_metadata(
            ShippedLanguage::Rust,
            vec![
                ("src/lib.rs", &root),
                (
                    &format!("src/{public}"),
                    "/// unix type\npub struct Task { pub fd: i32 }",
                ),
                (
                    &format!("src/{restricted}"),
                    "/// win type\npub(crate) enum Task { Handle }",
                ),
            ],
            None,
            Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
        )
        .expect("two conditional definitions");
        let publication = analysis.publication();
        let id = format!("{ROOT}/imp#Task");
        let object = publication
            .objects
            .iter()
            .find(|object| object.fqdn.as_ref().is_some_and(|held| held.as_str() == id))
            .expect("type");
        assert_eq!(object.kind.0, "struct");
        assert_eq!(object.documentation[0].text, "unix type");
        let first = publication
            .declarations
            .iter()
            .find(|row| row.symbol.as_str() == id)
            .expect("definition");
        assert!(first.unit.as_str().ends_with(public));
        assert_eq!(
            publication
                .documents
                .iter()
                .find(|doc| doc.identity == id)
                .expect("document")
                .unit,
            first.unit
        );
    }
}

#[test]
fn an_unidentified_impl_method_does_not_make_its_module_a_caller() {
    let source = "pub trait Tr { fn run(&self); } fn leaf() {} impl Tr for ::other::Item { fn run(&self) { leaf(); std::mem::drop(1); } } pub fn known() { leaf(); }";
    let analysis = fixture::package_result_with_metadata(
        ShippedLanguage::Rust,
        vec![("src/lib.rs", source)],
        None,
        Some((
            "Cargo.toml",
            "[package]\nname='beacon'\nversion='1.0.0'\nedition='2021'\n",
        )),
    )
    .expect("unplaced implementation");
    let calls = analysis
        .publication()
        .edges
        .iter()
        .filter(|edge| edge.kinds.contains(&EdgeKind::Calls))
        .map(|edge| (edge.from.as_str(), edge.to.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        [(
            "rift://symbol/rust/beacon#known",
            "rift://symbol/rust/beacon#leaf"
        )]
    );
}

#[test]
fn rust_impl_comments_belong_to_their_own_declarations() {
    for module in ["facade", "zfacade"] {
        for docs in ["", "/// The type.\n"] {
            let root = format!("pub mod task; pub mod {module};");
            let task = format!("{docs}pub struct Task;");
            let path = format!("src/{module}.rs");
            let analysis = fixture::package_result_with_metadata(
                ShippedLanguage::Rust,
                vec![("src/lib.rs", &root), ("src/task.rs", &task),
                (&path, "use crate::task::Task;\n/// The first block.\nimpl Task {}\n/// The second block.\nimpl Task {}")],
                None, Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
            ).expect("commented implementations");
            let publication = analysis.publication();
            let id = format!("{ROOT}/task#Task");
            let object = publication
                .objects
                .iter()
                .find(|object| object.fqdn.as_ref().is_some_and(|held| held.as_str() == id))
                .expect("type");
            assert_eq!(
                object.documentation.first().map(|doc| doc.text.as_str()),
                (!docs.is_empty()).then_some("The type.")
            );
            let blocks = publication
                .declarations
                .iter()
                .filter(|row| {
                    row.symbol.as_str() == id
                        && row.syntax_element_kind.as_deref() == Some("impl_item")
                })
                .map(|row| {
                    row.implementation_documentation
                        .as_deref()
                        .expect("impl docs")[0]
                        .text
                        .as_str()
                })
                .collect::<Vec<_>>();
            assert_eq!(blocks, ["The first block.", "The second block."]);
        }
    }
}

#[test]
fn rust_namespaces_separate_the_declarations_and_their_edges() {
    let source = r"
        pub struct A { pub name: u8 }
        pub trait P { fn go(&self); }
        pub trait Q { fn go(&self); }
        impl P for A { fn go(&self) { one() } }
        impl Q for A { fn go(&self) { two() } }
        impl A { pub fn name(&self) -> u8 { self.name } }
        pub fn one() {} pub fn two() {}
        pub mod value { pub fn f() {} }
        pub fn value() {}
        pub fn user() { value::f(); value() }
        macro_rules! item { () => {} }
        pub fn item() {}
        pub struct Make {} pub fn Make() {}
    ";
    let analysis = fixture::package_result_with_metadata(
        ShippedLanguage::Rust,
        vec![("src/lib.rs", source)],
        None,
        Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
    )
    .expect("package");
    let publication = analysis.publication();
    for suffix in [
        "#item@macro",
        "#item@value",
        "#Make@type",
        "#Make@value",
        "/value",
        "#value",
    ] {
        assert!(
            publication.objects.iter().any(|object| object
                .fqdn
                .as_ref()
                .is_some_and(|id| id.as_str() == format!("{ROOT}{suffix}"))),
            "{suffix}"
        );
    }
    for (kind, from, to) in [
        (EdgeKind::Contains, "#A", "#A/name@field"),
        (EdgeKind::Contains, "#A", "#A/name@value"),
        (EdgeKind::Reads, "#A/name@value", "#A/name@field"),
        (EdgeKind::Calls, "#A/go@trait(P)", "#one"),
        (EdgeKind::Calls, "#A/go@trait(Q)", "#two"),
        (EdgeKind::Overrides, "#A/go@trait(P)", "#P/go"),
        (EdgeKind::Overrides, "#A/go@trait(Q)", "#Q/go"),
        (EdgeKind::Contains, "/value", "/value#f"),
        (EdgeKind::Calls, "#user", "/value#f"),
        (EdgeKind::Calls, "#user", "#value"),
    ] {
        assert!(
            publication
                .edges
                .iter()
                .any(|edge| edge.kinds.contains(&kind)
                    && edge.from.as_str() == format!("{ROOT}{from}")
                    && edge.to.as_str() == format!("{ROOT}{to}")),
            "{kind:?} {from} -> {to}"
        );
    }
}

#[test]
fn trait_names_use_the_resolved_binding_only_on_collisions() {
    for different in [false, true] {
        let (first, second) = if different {
            (
                "impl P for A { fn go() { crate::one(); } }",
                "use crate::Q as P; impl P for A { fn go() { crate::two(); } }",
            )
        } else {
            (
                "#[cfg(loom)] impl P for A { fn go() {} }",
                "#[cfg(not(loom))] impl crate::P for A { fn go() {} }",
            )
        };
        let first = format!("use crate::{{A,P}}; {first}");
        let source = format!("use crate::A; {second}");
        let analysis = fixture::package_result_with_metadata(
            ShippedLanguage::Rust,
            vec![
                ("src/lib.rs", "pub struct A; pub trait P { fn go(); } pub trait Q { fn go(); } pub fn one() {} pub fn two() {} mod first; mod second;"),
                ("src/first.rs", first.as_str()),
                ("src/second.rs", source.as_str()),
            ],
            None,
            Some(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")),
        ).expect("package");
        let mut methods = analysis
            .publication()
            .declarations
            .iter()
            .filter_map(|row| {
                row.symbol
                    .as_str()
                    .strip_prefix(ROOT)?
                    .strip_prefix("#A/go")
            })
            .collect::<Vec<_>>();
        methods.sort_unstable();
        if different {
            let mut calls = analysis
                .publication()
                .edges
                .iter()
                .filter(|edge| edge.kinds.contains(&EdgeKind::Calls))
                .map(|edge| (edge.from.as_str(), edge.to.as_str()))
                .collect::<Vec<_>>();
            calls.sort_unstable();
            assert_eq!(
                calls,
                [
                    (
                        "rift://symbol/rust/beacon#A/go@trait(P)",
                        "rift://symbol/rust/beacon#one"
                    ),
                    (
                        "rift://symbol/rust/beacon#A/go@trait(Q)",
                        "rift://symbol/rust/beacon#two"
                    ),
                ]
            );
        }
        assert_eq!(
            methods,
            if different {
                ["@trait(P)", "@trait(Q)"]
            } else {
                ["", ""]
            }
        );
    }
}
