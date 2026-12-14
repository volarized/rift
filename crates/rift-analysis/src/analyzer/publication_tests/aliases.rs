//! Explicit package entry bindings retain defining identity and physical declarations.

use super::*;
use std::collections::BTreeSet;

const JAVASCRIPT: &str = "function format2(value) { return value; }\nclass SemVer { format(value) { return value; } }\nexport { format2 as format };\n";
const TYPESCRIPT: &str = "export declare function format(value: string): string;\n";

fn analysis(javascript: &str, captured_metadata: bool) -> PackageAnalysis {
    let package = rift_protocol::read::PackageIdentity {
        manager: "npm".to_owned(),
        registry: "registry.npmjs.org".to_owned(),
        name: "prettier".to_owned(),
        version: "3.8.5".to_owned(),
    };
    let owner = package.namespace().expect("defining package owner");
    let origin = ContributionOrigin::new(
        Some(rift_core::SourceLocation::Dependency { package }),
        rift_core::SourceKind::Authored,
    )
    .expect("authored package origin");
    let language = Language::from_identity_segment("javascript").expect("language");
    let implementation_path = ProjectPath::new("index.mjs").expect("implementation path");
    let types_path = ProjectPath::new("index.d.ts").expect("declaration path");
    let metadata_path = ProjectPath::new("package.json").expect("captured metadata path");
    let sources = [
        PackageSource::new(&implementation_path, javascript),
        PackageSource::new(&types_path, TYPESCRIPT),
    ];
    let metadata = [PackageSource::new(
        &metadata_path,
        "{\"name\":\"prettier\",\"version\":\"3.8.5\",\"main\":\"index.mjs\",\"types\":\"index.d.ts\"}",
    )];
    let context = if captured_metadata {
        metadata.as_slice()
    } else {
        &[]
    };
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &sources,
        ExactPackageLimits::new(3, 4096),
    )
    .expect("bounded selected package")
    .with_framework_context(context, &[])
    .expect("captured entry contract");
    PackageAnalyzer::analyze(input, 1).expect("normalized entry declarations")
}

fn identity(owner: &SymbolNamespace, names: &[&str]) -> SymbolAddress {
    let identity = crate::PackageAnalyzer::symbol_address(
        &(owner.clone()),
        &Language::from_identity_segment("javascript").expect("language"),
        &rift_protocol::identity::SymbolPath::module_specifier(
            names.first().expect("fixture module"),
            names[1..].iter().map(|name| (*name).to_owned()).collect(),
        ),
    )
    .expect("logical defining identity");
    SymbolAddress::parse(identity.as_str()).expect("canonical wire identity")
}

#[test]
fn javascript_reexports_publish_the_logical_export_name() {
    const MANIFEST: &str =
        r#"{"name":"beacon","version":"1.0.0","type":"module","exports":"./index.mjs"}"#;
    const LIB: &str = "export function edge() {}\n";
    for (written, name) in [
        ("ordinary", "ordinary"),
        (r#""with-dash""#, "with-dash"),
        ("'with-dash'", "with-dash"),
        (r#""with\u002ddash""#, "with-dash"),
        (r#""with.dot""#, "with.dot"),
        (r#""default""#, "default"),
        (r#""'with-dash'""#, "'with-dash'"),
        (r"'with\'quote'", r"'with\'quote'"),
        (r#""with\x2ddash""#, r#""with\x2ddash""#),
    ] {
        let statement = format!(r#"export {{ edge as {written} }} from "./lib.mjs";"#);
        let analysis =
            internal_modules::analyze(MANIFEST, &[("index.mjs", &statement), ("lib.mjs", LIB)]);
        let publication = analysis.publication();
        publication
            .validate_facts()
            .expect("valid reexport publication");
        assert_reexport_name(publication, "beacon", name, "index.mjs", &statement);
    }
    for (statement, forward, name) in [
        (
            "export * from './forward.mjs';",
            r#"export { edge as "with-dash" } from "./lib.mjs";"#,
            "with-dash",
        ),
        ("export * from './lib.mjs';", "", "edge"),
    ] {
        let mut files = vec![("index.mjs", statement), ("lib.mjs", LIB)];
        if !forward.is_empty() {
            files.push(("forward.mjs", forward));
        }
        let analysis = internal_modules::analyze(MANIFEST, &files);
        let publication = analysis.publication();
        publication
            .validate_facts()
            .expect("valid star publication");
        assert_reexport_name(publication, "beacon", name, "index.mjs", statement);
        if !forward.is_empty() {
            assert_reexport_name(
                publication,
                "beacon/forward.mjs",
                name,
                "forward.mjs",
                forward,
            );
        }
    }
}

#[test]
fn javascript_star_reexport_keeps_one_edge_per_written_occurrence_and_target() {
    const MANIFEST: &str =
        r#"{"name":"beacon","version":"1.0.0","type":"module","exports":"./index.mjs"}"#;
    const INDEX: &str = "export * from './bridge.mjs';";
    const BRIDGE: &str = "export * from './quoted.mjs'; export * from './ordinary.mjs';";
    const LIB: &str = "export function edge() {}";
    let files = [
        ("index.mjs", INDEX),
        ("bridge.mjs", BRIDGE),
        (
            "quoted.mjs",
            r#"export { edge as "ordinary" } from "./lib.mjs";"#,
        ),
        (
            "ordinary.mjs",
            "export { edge as ordinary } from './lib.mjs';",
        ),
        ("lib.mjs", LIB),
    ];
    let analysis = internal_modules::analyze(MANIFEST, &files);
    let publication = analysis.publication();
    publication
        .validate_facts()
        .expect("valid star publication");
    assert_reexport_name(publication, "beacon", "ordinary", "index.mjs", INDEX);
    let bridge = identity(&publication.namespace, &["beacon/bridge.mjs", "ordinary"]);
    assert_eq!(
        publication
            .edges
            .iter()
            .filter(|edge| edge.from == bridge && edge.kinds == [EdgeKind::Aliases])
            .count(),
        2,
        "both authored bridge statements"
    );

    let conflicting = [
        files[0],
        files[1],
        files[2],
        (
            "ordinary.mjs",
            "export { edge as ordinary } from './other.mjs';",
        ),
        files[4],
        ("other.mjs", LIB),
    ];
    let analysis = internal_modules::analyze(MANIFEST, &conflicting);
    let publication = analysis.publication();
    publication
        .validate_facts()
        .expect("valid star publication");
    let entry = identity(&publication.namespace, &["beacon", "ordinary"]);
    assert!(publication.edges.iter().all(|edge| {
        edge.kinds != [EdgeKind::Aliases] || (edge.from != entry && edge.from != bridge)
    }));
}

#[test]
fn javascript_string_selectors_resolve_the_authored_export() {
    const MANIFEST: &str =
        r#"{"name":"beacon","version":"1.0.0","type":"module","exports":"./index.mjs"}"#;
    const STAR: &str = r#"export * from "./lib.mjs";"#;
    for (selector, exported, name) in [
        ("'with-dash'", r#""with-dash""#, "with-dash"),
        (r#""with-dash""#, r#""with-dash""#, "with-dash"),
        (r#""with.dot""#, r#""with.dot""#, "with.dot"),
        ("'with.dot'", r#""with\u002edot""#, "with.dot"),
        ("'ordinary'", "ordinary", "ordinary"),
        ("ordinary", r#""ordinary""#, "ordinary"),
        (r"'with\'quote'", r"'with\'quote'", r"'with\'quote'"),
        (
            r#""with\x2ddash""#,
            r#""with\x2ddash""#,
            r#""with\x2ddash""#,
        ),
    ] {
        let statement = format!(r#"export {{ {selector} as publicName }} from "./lib.mjs";"#);
        let entry = format!("{statement}\n{STAR}\n");
        let lib = format!("function target() {{}}\nexport {{ target as {exported} }};\n");
        let analysis =
            internal_modules::analyze(MANIFEST, &[("index.mjs", &entry), ("lib.mjs", &lib)]);
        let publication = analysis.publication();
        publication
            .validate_facts()
            .expect("valid reexport publication");
        let target = identity(&publication.namespace, &["beacon/lib.mjs", "target"]);
        for (alias, written) in [("publicName", statement.as_str()), (name, STAR)] {
            assert_reexport_binding(publication, "beacon", alias, "index.mjs", written, &target);
        }
    }
}

#[test]
fn javascript_dotted_string_selector_keeps_the_namespace_export_distinct() {
    const MANIFEST: &str =
        r#"{"name":"beacon","version":"1.0.0","type":"module","exports":"./index.mjs"}"#;
    const NAMED: &str = r#"export { "bucket.dot" as publicName } from "./lib.mjs";"#;
    const NAMESPACE: &str = r#"export { bucket as scope } from "./lib.mjs";"#;
    let entry = format!("{NAMED}\n{NAMESPACE}");
    let analysis = internal_modules::analyze(
        MANIFEST,
        &[
            ("index.mjs", &entry),
            (
                "lib.mjs",
                "export * as bucket from './members.mjs';\nfunction target() {}\nexport { target as 'bucket.dot' };",
            ),
            ("members.mjs", "export function dot() {}"),
        ],
    );
    let publication = analysis.publication();
    publication
        .validate_facts()
        .expect("valid reexport publication");
    let target = identity(&publication.namespace, &["beacon/lib.mjs", "target"]);
    assert_reexport_binding(
        publication,
        "beacon",
        "publicName",
        "index.mjs",
        NAMED,
        &target,
    );
    let namespace = identity(&publication.namespace, &["beacon", "scope"]);
    let module = identity(&publication.namespace, &["beacon/members.mjs"]);
    assert!(publication.edges.iter().any(|edge| {
        edge.kinds == [EdgeKind::Aliases] && edge.from == namespace && edge.to == module
    }));
}

#[test]
fn javascript_unsupported_escape_does_not_match_the_same_literal_text() {
    const MANIFEST: &str =
        r#"{"name":"beacon","version":"1.0.0","type":"module","exports":"./index.mjs"}"#;
    const LITERAL: &str = r#"export { "\"with\\x2ddash\"" as publicName } from "./lib.mjs";"#;
    const UNSUPPORTED: &str = r#"export { "with\x2ddash" as unavailable } from "./lib.mjs";"#;
    let entry = format!("{LITERAL}\n{UNSUPPORTED}");
    let analysis = internal_modules::analyze(
        MANIFEST,
        &[
            ("index.mjs", &entry),
            (
                "lib.mjs",
                r#"function target() {} export { target as "\"with\\x2ddash\"" };"#,
            ),
        ],
    );
    let publication = analysis.publication();
    publication
        .validate_facts()
        .expect("valid reexport publication");
    let target = identity(&publication.namespace, &["beacon/lib.mjs", "target"]);
    assert_reexport_binding(
        publication,
        "beacon",
        "publicName",
        "index.mjs",
        LITERAL,
        &target,
    );
    let unsupported = identity(&publication.namespace, &["beacon", "unavailable"]);
    assert!(
        publication
            .edges
            .iter()
            .all(|edge| edge.from != unsupported)
    );
}

#[test]
fn javascript_star_reexport_does_not_forward_a_quoted_default() {
    const MANIFEST: &str =
        r#"{"name":"beacon","version":"1.0.0","type":"module","exports":"./index.mjs"}"#;
    let analysis = internal_modules::analyze(
        MANIFEST,
        &[
            ("index.mjs", "export * from './forward.mjs';"),
            (
                "forward.mjs",
                r#"export { edge as "default" } from "./lib.mjs";"#,
            ),
            ("lib.mjs", "export function edge() {}"),
        ],
    );
    let found = analysis.publication();
    found.validate_facts().expect("valid star publication");
    assert_reexport_name(
        found,
        "beacon/forward.mjs",
        "default",
        "forward.mjs",
        r#"export { edge as "default" } from "./lib.mjs";"#,
    );
    assert!(
        found
            .edges
            .iter()
            .filter(|edge| edge.kinds == [EdgeKind::Aliases])
            .all(|edge| {
                edge.occurrence
                    .as_ref()
                    .is_some_and(|site| !site.unit.as_str().ends_with("index.mjs"))
            })
    );
}

fn assert_reexport_name(
    publication: &PackagePublication,
    module: &str,
    name: &str,
    path: &str,
    written: &str,
) {
    let target = identity(&publication.namespace, &["beacon/lib.mjs", "edge"]);
    assert_reexport_binding(publication, module, name, path, written, &target);
}

fn assert_reexport_binding(
    publication: &PackagePublication,
    module: &str,
    name: &str,
    path: &str,
    written: &str,
    target: &SymbolAddress,
) {
    let alias = identity(&publication.namespace, &[module, name]);
    let unit = publication
        .units
        .iter()
        .find(|row| row.path.0 == path)
        .expect("export source unit");
    let target_declaration = publication
        .declarations
        .iter()
        .find(|row| &row.symbol == target)
        .expect("authored target");
    let object = publication
        .objects
        .iter()
        .find(|row| row.fqdn.as_ref() == Some(&alias))
        .unwrap_or_else(|| panic!("missing logical alias {alias}: {written}"));
    assert_eq!(object.name, name);
    assert!(object.kinds.contains(&SymbolKind::Alias));
    let bindings = publication
        .declarations
        .iter()
        .filter(|row| row.unit == unit.unit && row.source == written && row.symbol == alias)
        .collect::<Vec<_>>();
    let [binding] = bindings.as_slice() else {
        panic!("one written alias: {bindings:?}")
    };
    assert!(binding.source_complete);
    let start = unit
        .source
        .find(written)
        .expect("written source occurrence");
    assert_eq!(offset_in(binding.range.start), start);
    assert_eq!(offset_in(binding.range.end), start + written.len());
    let edges = publication
        .edges
        .iter()
        .filter(|edge| {
            edge.from == alias
                && edge.kinds == [EdgeKind::Aliases]
                && edge
                    .occurrence
                    .as_ref()
                    .is_some_and(|site| site.unit == unit.unit && site.range == binding.range)
        })
        .collect::<Vec<_>>();
    let [edge] = edges.as_slice() else {
        panic!("one written alias edge: {edges:?}")
    };
    assert_eq!(&edge.to, target);
    let contribution = edge
        .target_source
        .as_ref()
        .expect("authored target contribution");
    assert_eq!(contribution.unit, target_declaration.unit);
    assert_eq!(contribution.range, target_declaration.range);
}

#[test]
fn explicit_alias_keeps_defining_object_and_original_export_span() {
    let analysis = analysis(JAVASCRIPT, true);
    let publication = analysis.publication();
    let definition = identity(&publication.namespace, &["prettier", "format2"]);
    let alias = identity(&publication.namespace, &["prettier", "format"]);
    let nested = identity(&publication.namespace, &["prettier", "SemVer", "format"]);
    let object = publication
        .objects
        .iter()
        .find(|object| object.fqdn.as_ref() == Some(&definition))
        .expect("defining formatter object");
    assert_eq!(object.name, "format2");
    assert_eq!(object.language.name, "javascript");
    assert!(object.signatures.len() >= 2);
    assert_eq!(
        publication
            .objects
            .iter()
            .filter(|object| object.fqdn.as_ref() == Some(&definition))
            .count(),
        1
    );
    assert!(
        publication
            .objects
            .iter()
            .any(|object| object.fqdn.as_ref() == Some(&nested))
    );
    let bindings = publication
        .declarations
        .iter()
        .filter(|binding| binding.symbol == definition)
        .collect::<Vec<_>>();
    assert!(
        bindings
            .iter()
            .any(|binding| binding.unit.as_str().ends_with("index.mjs"))
    );
    assert!(
        bindings
            .iter()
            .any(|binding| binding.unit.as_str().ends_with("index.d.ts")
                && binding.source == "function format(value: string): string;"
                && TYPESCRIPT[usize::try_from(binding.range.start).expect("binding start")
                    ..usize::try_from(binding.range.end).expect("binding end")]
                    == binding.source)
    );
    for binding in bindings {
        assert!(binding.signature_indices.iter().all(|index| {
            usize::try_from(*index).is_ok_and(|index| index < object.signatures.len())
        }));
    }
    let edge = publication
        .edges
        .iter()
        .find(|edge| {
            edge.from == alias
                && edge.to == definition
                && edge.kinds.contains(&rift_protocol::read::EdgeKind::Aliases)
        })
        .expect("explicit alias edge");
    assert_eq!(edge.derivation, rift_protocol::read::EdgeDerivation::Syntax);
    assert!(edge.confidence.is_none());
    let occurrence = edge
        .occurrence
        .as_ref()
        .expect("original export occurrence");
    let unit = publication
        .units
        .iter()
        .find(|unit| unit.unit == occurrence.unit)
        .expect("admitted physical implementation unit");
    assert_eq!(unit.path.0, "index.mjs");
    let start = usize::try_from(occurrence.range.start).expect("source start");
    let end = usize::try_from(occurrence.range.end).expect("source end");
    assert_eq!(&unit.source[start..end], "export { format2 as format };");
    assert!(
        publication
            .declarations
            .iter()
            .any(|binding| binding.symbol == alias
                && binding.unit == occurrence.unit
                && binding.range == occurrence.range)
    );
}

#[test]
fn missing_entry_contract_keeps_both_physical_languages_unresolved() {
    let analysis = analysis(JAVASCRIPT, false);
    let publication = analysis.publication();
    assert!(
        publication
            .objects
            .iter()
            .any(|object| object.name == "format2")
    );
    assert!(
        publication
            .objects
            .iter()
            .any(|object| object.name == "format")
    );
    assert!(
        publication
            .objects
            .iter()
            .all(|object| object.fqdn.is_none())
    );
    assert!(publication.declarations.is_empty());
    assert!(publication.edges.is_empty());
    assert!(
        publication
            .coverage
            .iter()
            .all(|coverage| !coverage.identity_complete)
    );
    assert_eq!(publication.units.len(), 2);
}

#[test]
fn alias_collision_retains_definitions_without_arbitrary_target() {
    let analysis = analysis(
        "function format(value) { return value; }\nfunction format2(value) { return value; }\nexport { format2 as format };\n",
        true,
    );
    let publication = analysis.publication();
    let lexical = identity(&publication.namespace, &["prettier", "format"]);
    let other = identity(&publication.namespace, &["prettier", "format2"]);
    assert!(
        publication
            .objects
            .iter()
            .any(|object| object.fqdn.as_ref() == Some(&lexical))
    );
    assert!(
        publication
            .objects
            .iter()
            .any(|object| object.fqdn.as_ref() == Some(&other))
    );
    assert!(
        !publication
            .edges
            .iter()
            .any(|edge| edge.from == lexical && edge.to == other)
    );
    assert!(
        publication
            .coverage
            .iter()
            .all(|coverage| !coverage.identity_complete)
    );
}

#[test]
fn public_alias_keeps_original_export_binding_and_incoming_target() {
    let analysis = analysis(JAVASCRIPT, true);
    let publication = analysis.publication();
    let definition = identity(&publication.namespace, &["prettier", "format2"]);
    let alias = identity(&publication.namespace, &["prettier", "format"]);
    let edge = publication
        .edges
        .iter()
        .find(|edge| {
            edge.from == alias
                && edge.to == definition
                && edge.kinds.contains(&rift_protocol::read::EdgeKind::Aliases)
        })
        .expect("explicit alias edge");
    assert_eq!(edge.derivation, rift_protocol::read::EdgeDerivation::Syntax);
    assert!(edge.confidence.is_none());
    let occurrence = edge
        .occurrence
        .as_ref()
        .expect("original export occurrence");
    let unit = publication
        .units
        .iter()
        .find(|unit| unit.unit == occurrence.unit)
        .expect("admitted physical implementation unit");
    assert_eq!(unit.path.0, "index.mjs");
    let start = usize::try_from(occurrence.range.start).expect("source start");
    let end = usize::try_from(occurrence.range.end).expect("source end");
    assert_eq!(&unit.source[start..end], "export { format2 as format };");
    let binding = publication
        .declarations
        .iter()
        .find(|binding| {
            binding.symbol == alias
                && binding.unit == occurrence.unit
                && binding.range == occurrence.range
        })
        .expect("original alias declaration binding");
    assert!(
        binding.public,
        "checked public alias retains its public binding"
    );
    assert!(binding.source_complete);
    assert_eq!(binding.source, "export { format2 as format };");
    assert_eq!(&unit.source[start..end], binding.source);
    assert_eq!(
        publication
            .edges
            .iter()
            .filter(|incoming| incoming.to == definition
                && incoming.from == binding.symbol
                && incoming.occurrence.as_ref().is_some_and(
                    |source| source.unit == binding.unit && source.range == binding.range
                ))
            .count(),
        1,
        "original public alias has one incoming target and occurrence"
    );
    let alias_object = publication
        .objects
        .iter()
        .find(|object| object.fqdn.as_ref() == Some(&alias))
        .expect("established alias object");
    assert!(
        alias_object
            .kinds
            .contains(&rift_protocol::read::SymbolKind::Alias)
    );
    assert!(
        alias_object
            .kinds
            .contains(&rift_protocol::read::SymbolKind::Public)
    );
}

/// Every alias `module` publishes, by name, in either ECMAScript language.
fn alias_names(publication: &PackagePublication, module: &str) -> BTreeSet<String> {
    publication
        .objects
        .iter()
        .filter(|object| object.kinds.contains(&SymbolKind::Alias))
        .filter(|object| {
            object.fqdn.as_ref().is_some_and(|fqdn| {
                rift_protocol::identity::SymbolAddress::parse(fqdn.as_str())
                    .expect("published identity")
                    .path()
                    .specifier()
                    == module
            })
        })
        .map(|object| object.name.clone())
        .collect()
}

#[test]
fn reserved_word_export_names_publish_the_written_name() {
    const LOCAL: &str = "function _catch() {}
function _null() {}
function a() {}
export { _catch as catch, _null as null, a as b };
";
    const LIB: &str =
        "function _catch() {}\nfunction _void() {}\nexport { _catch as catch, _void as void };\n";
    const MEMBERS: &str = "export function edge() {}\n";
    const REEXPORTS: &str = "export { catch, void as instanceof } from './lib.mjs';
export * as typeof from './members.mjs';
import { catch as caught } from './lib.mjs';
export { caught };
";
    for extension in ["mjs", "ts"] {
        let entry = format!("index.{extension}");
        let manifest = format!(
            r#"{{"name":"beacon","version":"1.0.0","type":"module","exports":"./{entry}"}}"#
        );
        let barrel = format!("export * from './{entry}';\n");
        let analysis =
            internal_modules::analyze(&manifest, &[(&entry, LOCAL), ("barrel.mjs", &barrel)]);
        let publication = analysis.publication();
        publication.validate_facts().expect("valid publication");
        let expected = ["b", "catch", "null"].map(str::to_owned);
        assert_eq!(
            alias_names(publication, "beacon"),
            BTreeSet::from(expected.clone()),
            "{entry}"
        );
        assert_eq!(
            alias_names(publication, "beacon/barrel.mjs"),
            BTreeSet::from(expected),
            "barrel of {entry}"
        );
    }
    let analysis = internal_modules::analyze(
        r#"{"name":"beacon","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
        &[
            ("index.mjs", REEXPORTS),
            ("lib.mjs", LIB),
            ("members.mjs", MEMBERS),
        ],
    );
    let publication = analysis.publication();
    publication.validate_facts().expect("valid publication");
    assert_eq!(
        alias_names(publication, "beacon"),
        BTreeSet::from(["catch", "caught", "instanceof", "typeof"].map(str::to_owned))
    );
    let imported = identity(&publication.namespace, &["beacon", "caught"]);
    let target = identity(&publication.namespace, &["beacon/lib.mjs", "_catch"]);
    assert!(
        publication.edges.iter().any(|edge| {
            edge.kinds == [EdgeKind::Aliases] && edge.from == imported && edge.to == target
        }),
        "the imported reserved name resolves to its export"
    );
    assert_reexport_binding(
        publication,
        "beacon",
        "catch",
        "index.mjs",
        "export { catch, void as instanceof } from './lib.mjs';",
        &target,
    );
    let namespace = identity(&publication.namespace, &["beacon", "typeof"]);
    let module = identity(&publication.namespace, &["beacon/members.mjs"]);
    assert!(publication.edges.iter().any(|edge| {
        edge.kinds == [EdgeKind::Aliases] && edge.from == namespace && edge.to == module
    }));
}
