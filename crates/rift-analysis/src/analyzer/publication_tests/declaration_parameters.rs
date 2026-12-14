//! Checked parameters of complete named signatures in a declaration file.

use super::*;
use rift_protocol::read::{EdgeDerivation, EdgeProvider};

#[test]
fn typescript_merged_namespace_types_have_edges_inside_and_outside() {
    for path in ["index.d.ts", "index.ts"] {
        for (ambient, implementation, members) in [
            (
                "declare class Dock { a(p: Dock.Opt): void; b(cb: Cb<Dock.Opt>): Promise<Dock.Opt[]> }",
                "class Dock { a(p: Dock.Opt): void {} b(cb: Cb<Dock.Opt>): Promise<Dock.Opt[]> { throw 0; } }",
                &["Dock/a", "Dock/b"][..],
            ),
            (
                "declare function Dock(p: Dock.Opt): Dock.Opt;",
                "function Dock(p: Dock.Opt): Dock.Opt { return p; }",
                &["Dock"][..],
            ),
            (
                "declare enum Dock { First }",
                "enum Dock { First }",
                &[][..],
            ),
        ] {
            let (declaration, namespace) = if path == "index.d.ts" {
                (
                    ambient,
                    "declare namespace Dock { interface Opt { x: number } type Inside = Dock.Opt; }",
                )
            } else {
                (
                    implementation,
                    "namespace Dock { export interface Opt { x: number } export type Inside = Dock.Opt; }",
                )
            };
            let source = format!(
                "{declaration}\n\
                 {namespace}\n\
                 interface Cb<T> {{ (t: T): void }}\n\
                 export type Q = Dock.Opt;\n\
                 export {{ Dock, Cb }};\n"
            );
            let manifest = format!(r#"{{"name":"beacon","version":"1.0.0","types":"{path}"}}"#);
            let result = fixture::package_result_with_metadata(
                ShippedLanguage::TypeScript,
                vec![(path, source.as_str())],
                None,
                Some(("package.json", &manifest)),
            )
            .expect("merged namespace package");
            assert!(
                result
                    .files()
                    .iter()
                    .all(|held| !held.file().syntax().has_errors())
            );
            let graph = result.publication();
            graph
                .validate_facts()
                .expect("valid merged namespace facts");
            for (offset, spelling) in source.match_indices("Dock.Opt") {
                let range = TextRange {
                    start: u64::try_from(offset).expect("type start"),
                    end: u64::try_from(offset + spelling.len()).expect("type end"),
                };
                assert!(
                    graph.edges.iter().any(|edge| {
                        edge.to.as_str().ends_with("#Dock/Opt")
                            && edge.kinds == [EdgeKind::HasType]
                            && edge
                                .occurrence
                                .as_ref()
                                .is_some_and(|site| site.range == range)
                    }),
                    "missing type occurrence at {offset} in {path}: {declaration}"
                );
            }
            for owner in ["Q", "Dock/Inside"]
                .into_iter()
                .chain(members.iter().copied())
            {
                assert!(
                    graph.edges.iter().any(|edge| {
                        edge.from.as_str().ends_with(&format!("#{owner}"))
                            && edge.to.as_str().ends_with("#Dock/Opt")
                            && edge.kinds.contains(&EdgeKind::HasType)
                    }),
                    "missing {owner} has_type Dock.Opt in {path}: {declaration}"
                );
            }
        }
    }
}

#[test]
fn typescript_merged_namespace_lookup_preserves_shadowing_and_ambiguity() {
    const MANIFEST: &str = r#"{"name":"beacon","version":"1.0.0","types":"index.d.ts"}"#;
    for source in [
        "declare class Dock {} declare class Dock {} declare namespace Dock { interface Opt {} } export type Q = Dock.Opt;",
        "declare class Dock {} declare namespace Dock { interface Opt {} } export declare function shadow<Dock>(p: Dock.Opt): void;",
    ] {
        let result = fixture::package_result_with_metadata(
            ShippedLanguage::TypeScript,
            vec![("index.d.ts", source)],
            None,
            Some(("package.json", MANIFEST)),
        )
        .expect("competing namespace package");
        let graph = result.publication();
        graph
            .validate_facts()
            .expect("valid competing namespace facts");
        assert!(
            graph.edges.iter().all(|edge| {
                edge.kinds != [EdgeKind::HasType] || !edge.to.as_str().ends_with("#Dock/Opt")
            }),
            "{source}"
        );
    }
}

#[test]
fn declaration_keyof_index_recovers_every_checked_nested_member() {
    const ROUTES: &str = concat!(
        "export interface Routes {\n",
        "  \"/one\": { response: number; parameters: boolean };\n",
        "  \"/two\": { response: string; parameters: boolean };\n",
        "}\n",
        "export interface Other { \"/one\": { response: number }; }\n",
        "export interface Open { [route: string]: { response: number }; one: { response: number }; }\n",
        "export interface Incomplete { one: { response: number }; two: { parameters: number }; }\n",
    );
    const USE: &str = concat!(
        "import type { Routes, Other, Open, Incomplete } from './routes.js';\n",
        "export interface Pager {\n",
        "  <R extends keyof Routes>(route: R): Promise<Routes[R][\"response\"]>;\n",
        "}\n",
        "export type Arguments<R extends keyof Routes> = Routes[R][\"parameters\"];\n",
        "export type Wrong<R extends keyof Other> = Routes[R][\"response\"];\n",
        "export type Dynamic<R extends keyof Open> = Open[R][\"response\"];\n",
        "export type Absent<R extends keyof Incomplete> = Incomplete[R][\"response\"];\n",
        "export type Shadow<R extends keyof Routes> = { <R extends keyof Other>(): Routes[R][\"response\"]; };\n",
    );
    for (prefix, declaration) in [(ROUTES, "index.d.ts"), ("", "routes.d.ts")] {
        let use_text = if declaration == "index.d.ts" {
            USE.split_once('\n').expect("relative import line").1
        } else {
            USE
        };
        let source = format!("{prefix}{use_text}");
        let mut files = vec![("index.d.ts", source.as_str())];
        if declaration == "routes.d.ts" {
            files.push((declaration, ROUTES));
        }
        let result = fixture::package_result_with_metadata(
            ShippedLanguage::TypeScript,
            files,
            None,
            Some((
                "package.json",
                r#"{"name":"beacon","version":"1.0.0","type":"module","types":"./index.d.ts"}"#,
            )),
        )
        .expect("checked declarations");
        let graph = result.publication();
        graph.validate_facts().expect("checked graph");
        let unit = &graph
            .units
            .iter()
            .find(|unit| unit.path.0 == "index.d.ts")
            .expect("use unit")
            .unit;
        for (line, member, target_count) in [
            ("<R extends keyof Routes>(route:", "response", 2),
            ("export type Arguments<", "parameters", 2),
            ("export type Wrong<", "response", 0),
            ("export type Dynamic<", "response", 0),
            ("export type Absent<", "response", 0),
            ("export type Shadow<", "response", 0),
        ] {
            let start = source.find(line).expect("written declaration");
            let token = format!("\"{member}\"");
            let begin = start + source[start..].find(&token).expect("written selector");
            let range = TextRange {
                start: u64::try_from(begin).expect("start"),
                end: u64::try_from(begin + token.len()).expect("end"),
            };
            let references = graph
                .edges
                .iter()
                .filter(|edge| {
                    edge.kinds == [EdgeKind::References]
                        && edge
                            .occurrence
                            .as_ref()
                            .is_some_and(|site| &site.unit == unit && site.range == range)
                        && edge.to.as_str().ends_with(&format!("/{member}"))
                })
                .map(|edge| edge.to.as_str())
                .collect::<BTreeSet<_>>();
            assert_eq!(
                references.len(),
                target_count,
                "{declaration} {line}: {references:?}"
            );
            if target_count > 0 {
                for route in ["/one", "/two"] {
                    let expected = ["Routes".to_owned(), route.to_owned(), member.to_owned()];
                    assert!(
                        references.iter().any(|target| {
                            rift_protocol::identity::SymbolAddress::parse(target)
                                .expect("checked member identity")
                                .qualified_path()
                                .ends_with(&expected)
                        }),
                        "{declaration} {line}: {references:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn conditional_keyof_selectors_follow_the_matching_true_branch() {
    const SOURCE: &str = concat!(
        "interface Routes { one: { response: number }; two: { response: string }; }\n",
        "interface Other { three: { response: number }; }\n",
        "declare namespace Request { type Route = string; }\n",
        "export type Positive<R extends string> = R extends keyof Routes ? Routes[R][\"response\"] : never;\n",
        "export type Opaque<R extends Request.Route> = R extends keyof Routes ? Promise<Routes[R][\"response\"]> : never;\n",
        "export type False<R> = R extends keyof Routes ? never : Routes[R][\"response\"];\n",
        "export type WrongObject<R> = R extends keyof Other ? Routes[R][\"response\"] : never;\n",
        "export type WrongKey<R, S> = S extends keyof Routes ? Routes[R][\"response\"] : never;\n",
        "export type Shadow<R> = R extends keyof Routes ? { <R>(): Routes[R][\"response\"]; } : never;\n",
        "export type Impossible<R extends false> = R extends keyof Routes ? Routes[R][\"response\"] : never;\n",
        "export type Narrow<R extends 'one'> = R extends keyof Routes ? Routes[R][\"response\"] : never;\n",
    );
    let result = fixture::package_result_with_metadata(
        ShippedLanguage::TypeScript,
        vec![("index.d.ts", SOURCE)],
        None,
        Some((
            "package.json",
            r#"{"name":"beacon","version":"1.0.0","type":"module","types":"./index.d.ts"}"#,
        )),
    )
    .expect("checked declarations");
    let graph = result.publication();
    graph.validate_facts().expect("checked graph");
    for (name, count) in [
        ("Positive", 2),
        ("Opaque", 2),
        ("False", 0),
        ("WrongObject", 0),
        ("WrongKey", 0),
        ("Shadow", 0),
        ("Impossible", 0),
        ("Narrow", 0),
    ] {
        let declaration = SOURCE.find(name).expect("type name");
        let token = "\"response\"";
        let start = declaration + SOURCE[declaration..].find(token).expect("selector");
        let range = TextRange {
            start: u64::try_from(start).expect("start"),
            end: u64::try_from(start + token.len()).expect("end"),
        };
        let targets = graph
            .edges
            .iter()
            .filter(|edge| {
                edge.kinds == [EdgeKind::References]
                    && edge
                        .occurrence
                        .as_ref()
                        .is_some_and(|site| site.range == range)
                    && edge.to.as_str().ends_with("/response")
            })
            .map(|edge| edge.to.as_str())
            .collect::<BTreeSet<_>>();
        assert_eq!(targets.len(), count, "{name}: {targets:?}");
        if count == 2 {
            assert!(
                targets
                    .iter()
                    .any(|target| target.ends_with("#Routes/one/response"))
            );
            assert!(
                targets
                    .iter()
                    .any(|target| target.ends_with("#Routes/two/response"))
            );
        }
    }
}

#[test]
fn declaration_indexed_access_preserves_written_property_reference() {
    const TYPE: &str = "export interface Preferences { transport: string; }\n";
    const USE: &str = concat!(
        "export type Transport = Preferences[\"transport\"];\n",
        "export type Missing = Preferences[\"absent\"];\n",
        "export type Key = 'transport';\n",
        "export type Computed = Preferences[Key];\n",
    );
    for (prefix, declaration) in [
        (TYPE, "index.d.ts"),
        ("import { Preferences } from './leaf.js';\n", "leaf.d.ts"),
    ] {
        let source = format!("{prefix}{USE}");
        let mut files = vec![("index.d.ts", source.as_str())];
        if declaration == "leaf.d.ts" {
            files.push((declaration, TYPE));
        }
        let result = fixture::package_result_with_metadata(
            ShippedLanguage::TypeScript,
            files,
            None,
            Some((
                "package.json",
                r#"{"name":"beacon","version":"1.0.0","type":"module","types":"./index.d.ts"}"#,
            )),
        )
        .expect("written declaration files");
        let graph = result.publication();
        graph.validate_facts().expect("checked publication");
        let source_unit = graph
            .units
            .iter()
            .find(|unit| unit.path.0 == "index.d.ts")
            .expect("indexed access source");
        let references = |at: &str, within: usize, size: usize, suffix: &str| {
            let start = source.find(at).expect("written access") + within;
            let range = TextRange {
                start: u64::try_from(start).expect("source start"),
                end: u64::try_from(start + size).expect("source end"),
            };
            graph.edges.iter().any(|edge| {
                edge.to.as_str().ends_with(suffix)
                    && edge
                        .occurrence
                        .as_ref()
                        .is_some_and(|site| site.unit == source_unit.unit && site.range == range)
            })
        };
        assert!(references(
            "Preferences[\"transport\"]",
            0,
            "Preferences".len(),
            "#Preferences"
        ));
        assert!(references("[Key]", 1, "Key".len(), "#Key"));
        assert!(!references(
            "[\"absent\"]",
            2,
            "absent".len(),
            "#Preferences/transport"
        ));
        assert!(references(
            "[\"transport\"]",
            2,
            "transport".len(),
            "#Preferences/transport"
        ));
    }
}

#[test]
fn declaration_destructured_parameter_references_written_type_properties() {
    const SOURCE: &str = concat!(
        "declare const computed: unique symbol;\n",
        "export declare function unpack(\n",
        "  { transport, enabled: use, absent, [computed]: other }: { transport?: string; enabled: boolean },\n",
        "): void;\n",
    );
    let analysis = fixture::package_result_with_metadata(
        ShippedLanguage::TypeScript,
        vec![("index.d.ts", SOURCE)],
        None,
        Some((
            "package.json",
            r#"{"name":"beacon","version":"1.0.0","type":"module","types":"./index.d.ts"}"#,
        )),
    )
    .expect("written declaration file");
    let graph = analysis.publication();
    graph.validate_facts().expect("checked publication");
    let declared_properties = graph
        .declarations
        .iter()
        .filter(|row| row.syntax_element_kind.as_deref() == Some("property_signature"))
        .map(|row| &row.symbol)
        .collect::<BTreeSet<_>>();
    let property_reference = |needle: &str, prefix: usize, size: usize| {
        let offset = SOURCE.find(needle).expect("written selector") + prefix;
        let start = u64::try_from(offset).expect("byte offset");
        let end = start + u64::try_from(size).expect("name bytes");
        let range = TextRange { start, end };
        graph.edges.iter().find(|edge| {
            declared_properties.contains(&edge.to)
                && edge
                    .occurrence
                    .as_ref()
                    .is_some_and(|site| site.range == range)
        })
    };
    for property in ["transport", "enabled"] {
        let edge = property_reference(property, 0, property.len())
            .unwrap_or_else(|| panic!("missing selector {property}"));
        assert!(edge.to.as_str().ends_with(&format!("/{property}")));
    }
    assert!(property_reference("enabled: use", "enabled: ".len(), "use".len()).is_none());
    assert!(property_reference("absent", 0, "absent".len()).is_none());
    assert!(property_reference("[computed]", 1, "computed".len()).is_none());
}

const ORDINARY: &str = concat!(
    "declare function prepare(item: string, optional?: number): string;\n",
    "declare class Shelf { open(entry: string): string; }\n",
    "export { prepare, Shelf };\n",
);
const CONTROLS: &str = concat!(
    "export type Source = import('./leaf.js').Source;\n",
    "export type Reader = (key: string) => string;\n",
    "export declare function predicate(unknownItem: unknown): unknownItem is import('./leaf.js').Source;\n",
    "export declare function lookup(unknownKey: import('./leaf.js').Source['mode']): string;\n",
    "export declare function duplicate(unique: string): string;\n",
    "export declare function duplicate(unique: number): number;\n",
);

#[test]
fn checked_named_declaration_parameters_survive_a_separate_import_type() {
    for (path, types) in [
        ("lib/typed.d.ts", "./index.d.ts"),
        ("lib/typed.d.ts", "./lib/typed.d.ts"),
        ("lib/typed.ts", "./index.d.ts"),
    ] {
        let source = format!("{ORDINARY}{CONTROLS}");
        let manifest =
            format!(r#"{{"name":"beacon","version":"1.0.0","type":"module","types":"{types}"}}"#);
        let analysis = fixture::package_result_with_metadata(
            ShippedLanguage::TypeScript,
            vec![
                ("index.d.ts", "export * from './lib/typed.js';\n"),
                (
                    "lib/leaf.d.ts",
                    "export interface Source { mode: string; }\n",
                ),
                (path, &source),
            ],
            None,
            Some(("package.json", &manifest)),
        )
        .expect("selected declaration package");
        let (publication, files, _, _) = analysis.into_parts();
        publication.validate_facts().expect("checked publication");
        let held = files
            .iter()
            .find(|file| file.file().path().as_str() == path)
            .expect("authored source");
        assert!(!held.file().syntax().has_errors());
        let unit = publication
            .units
            .iter()
            .find(|unit| unit.path.0 == path)
            .expect("source unit");
        assert!(unit.source_complete && unit.source == source);
        let parameters = publication
            .declarations
            .iter()
            .filter(|row| row.unit == unit.unit)
            .filter_map(|row| {
                let object = publication
                    .objects
                    .iter()
                    .find(|object| object.fqdn.as_ref() == Some(&row.symbol))?;
                object.kinds.contains(&SymbolKind::Parameter).then_some(row)
            })
            .collect::<Vec<_>>();
        assert_eq!(parameters.len(), 8, "{path}");
        for (owner, name) in [
            ("prepare", "item"),
            ("prepare", "optional"),
            ("Shelf/open", "entry"),
            ("predicate", "unknownItem"),
            ("lookup", "unknownKey"),
        ] {
            let start =
                u64::try_from(source.find(name).expect("written identifier")).expect("byte offset");
            let end = start + u64::try_from(name.len()).expect("length");
            assert!(parameters.iter().any(|row| {
                row.symbol.as_str().ends_with(&format!("#{owner}/{name}"))
                    && row.range == (TextRange { start, end })
            }));
        }
    }
}

const SELECTORS: &str = concat!(
    "// é\n",
    "declare function prepare(item: string): string;\n",
    "declare class Shelf { open(entry: string): string; }\n",
    "interface LocalType { mode: string; }\n",
    "export { prepare as outward, Shelf };\n",
    "export type { LocalType };\n",
    "export type Source = import('./leaf.js').Source;\n",
    "declare function uncertain(value: import('./leaf.js').Source['mode']): string;\n",
    "declare const clash: string; declare const clash: number;\n",
    "export { clash, Missing, uncertain };\n",
    "declare namespace Inner { export interface Inside { value: string; } }\n",
    "export { Inside };\n",
    "export { Source as Broken from './leaf.js';\n",
    "export { External } from './leaf.js';\n",
);

#[test]
fn checked_local_export_selectors_survive_a_separate_import_type() {
    for (path, types, expected) in [
        ("lib/typed.d.ts", "./index.d.ts", 4),
        ("lib/typed.d.ts", "./lib/typed.d.ts", 4),
        ("lib/typed.ts", "./index.d.ts", 0),
    ] {
        let manifest =
            format!(r#"{{"name":"beacon","version":"1.0.0","type":"module","types":"{types}"}}"#);
        let analysis = fixture::package_result_with_metadata(
            ShippedLanguage::TypeScript,
            vec![
                ("index.d.ts", "export * from './lib/typed.js';\n"),
                ("lib/leaf.d.ts", "export interface Source { mode: string; } export interface External { active: boolean; }\n"),
                (path, SELECTORS),
            ],
            None,
            Some(("package.json", &manifest)),
        )
        .expect("selected declaration package");
        let (publication, files, semantics, _) = analysis.into_parts();
        publication.validate_facts().expect("checked publication");
        let held = files
            .iter()
            .find(|file| file.file().path().as_str() == path)
            .expect("authored source");
        assert!(held.file().syntax().has_errors());
        let unit = publication
            .units
            .iter()
            .find(|unit| unit.path.0 == path)
            .expect("source unit");
        assert!(unit.source_complete && unit.source == SELECTORS);
        let references = publication
            .edges
            .iter()
            .filter(|edge| {
                edge.kinds == [EdgeKind::References]
                    && edge
                        .occurrence
                        .as_ref()
                        .is_some_and(|site| site.unit == unit.unit)
            })
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(references.len(), expected, "{path}");
        if expected == 0 {
            continue;
        }
        let module = publication
            .declarations
            .iter()
            .find(|declaration| {
                declaration.unit == unit.unit
                    && publication.objects.iter().any(|object| {
                        object.fqdn.as_ref() == Some(&declaration.symbol)
                            && object.kinds.contains(&SymbolKind::Module)
                    })
            })
            .expect("physically placed module");
        for (statement, name) in [
            ("prepare as outward", "prepare"),
            ("Shelf };", "Shelf"),
            ("LocalType };", "LocalType"),
            ("uncertain };", "uncertain"),
        ] {
            let start = u64::try_from(SELECTORS.find(statement).expect("written selector"))
                .expect("byte offset");
            let end = start + u64::try_from(name.len()).expect("identifier length");
            let target = format!("{}#{name}", module.symbol.as_str());
            assert!(
                references.iter().any(|edge| {
                    edge.from == module.symbol
                        && edge.to.as_str() == target
                        && edge.provider == EdgeProvider::Static
                        && edge.derivation == EdgeDerivation::Resolution
                        && edge
                            .occurrence
                            .as_ref()
                            .is_some_and(|site| site.range == TextRange { start, end })
                }),
                "{path}: {target}"
            );
        }
        assert!(
            publication
                .edges
                .iter()
                .any(|edge| edge.kinds == [EdgeKind::Aliases]
                    && edge.from.as_str().ends_with("#outward")
                    && edge.to.as_str() == format!("{}#prepare", module.symbol.as_str()))
        );

        assert_local_export_bounds(&publication, &semantics, &unit.unit, &references);
    }
}

fn assert_local_export_bounds(
    publication: &PackagePublication,
    semantics: &crate::WorkspaceSemantics,
    unit: &rift_protocol::read::SourceAddress,
    references: &[rift_protocol::index::StoredEdge],
) {
    let prior = publication
        .edges
        .iter()
        .filter(|edge| !references.contains(edge))
        .cloned()
        .collect::<Vec<_>>();
    assert!(!prior.is_empty());
    for spare in [0, 1, references.len()] {
        let mut records = Records {
            objects: publication.objects.clone(),
            declarations: publication.declarations.clone(),
            units: publication.units.clone(),
            edges: prior.clone(),
            ..Records::default()
        };
        records.retain_incomplete_local_export_references(semantics, prior.len() + spare);
        assert_eq!(&records.edges[..prior.len()], prior.as_slice());
        assert_eq!(records.edges.len(), prior.len() + spare);
        assert!(
            records.edges[prior.len()..]
                .iter()
                .all(|edge| references.contains(edge))
        );
    }
    let mut records = Records {
        objects: publication.objects.clone(),
        declarations: publication.declarations.clone(),
        units: publication.units.clone(),
        edges: prior.clone(),
        ..Records::default()
    };
    for retained in &mut records.units {
        if retained.unit == *unit {
            retained.source_complete = false;
        }
    }
    records.retain_incomplete_local_export_references(semantics, prior.len() + references.len());
    assert_eq!(records.edges, prior);
}
#[test]
fn mapped_type_parameters_keep_their_exact_alias_and_distinct_bodies() {
    const MANIFEST: &str =
        r#"{"name":"beacon","version":"1.0.0","type":"module","types":"./index.d.ts"}"#;
    const SOURCE: &str = concat!(
        "export type Copy<T> = { [Key in keyof T]: { [Key in keyof T]: T[Key] } };\n",
        "export type Remap<T> = { [Key in keyof T as Exclude<Key, 'omitted'>]?: T[Key] };\n",
        "export type Ordinary<T, Key extends keyof T> = T[Key];\n",
        "export interface Lookup { [key: string]: number }\n",
    );
    for (path, export) in [
        ("lib/copy.d.ts", "export * from './lib/copy.js';"),
        ("lib/copy.d.cts", "export * from './lib/copy.cjs';"),
    ] {
        for competing in [false, true] {
            let source = if competing {
                format!("{SOURCE}export type Copy<T> = T;\n")
            } else {
                SOURCE.to_owned()
            };
            let analysis = fixture::package_result_with_metadata(
                ShippedLanguage::TypeScript,
                vec![("index.d.ts", export), (path, &source)],
                None,
                Some(("package.json", MANIFEST)),
            )
            .expect("selected declarations");
            let publication = analysis.publication();
            publication.validate_facts().expect("valid declarations");
            let unit = publication
                .units
                .iter()
                .find(|unit| unit.path.0 == path)
                .expect("written source");
            assert!(unit.source_complete && unit.source == source);
            let rows = publication
                .declarations
                .iter()
                .filter(|row| row.unit == unit.unit);
            for written in ["Key extends", "[key:"] {
                let start = source.find(written).expect("written incumbent")
                    + usize::from(written.starts_with('['));
                let start = u64::try_from(start).expect("incumbent offset");
                assert!(
                    rows.clone()
                        .any(|row| row.range.start == start && row.range.end == start + 3)
                );
            }
            let mut matched = std::collections::BTreeSet::new();
            for (index, (offset, _)) in source.match_indices("Key in").enumerate() {
                let start = u64::try_from(offset).expect("mapped offset");
                let row = rows
                    .clone()
                    .find(|row| row.range.start == start && row.range.end == start + 3);
                if competing && index < 2 {
                    assert!(row.is_none());
                    continue;
                }
                let row = row.expect("written mapped parameter");
                assert!(row.source_complete && row.source == "Key");
                let object = publication
                    .objects
                    .iter()
                    .find(|object| object.fqdn.as_ref() == Some(&row.symbol))
                    .expect("mapped parameter object");
                assert!(object.kinds.contains(&SymbolKind::TypeParameter));
                let owner = object.container.as_ref().expect("type alias owner");
                assert!(
                    owner
                        .as_str()
                        .ends_with(if index < 2 { "#Copy" } else { "#Remap" })
                );
                let alias = rows
                    .clone()
                    .find(|candidate| &candidate.symbol == owner)
                    .expect("written alias declaration");
                assert_eq!(row.public, alias.public);
                assert!(
                    publication
                        .edges
                        .iter()
                        .all(|edge| { edge.to != row.symbol || edge.occurrence.is_none() })
                );
                assert!(matched.insert(row.symbol.as_str()));
            }
            assert_eq!(matched.len(), if competing { 1 } else { 3 });
        }
    }
}

#[test]
fn mapped_type_parameters_use_only_remaining_declaration_capacity() {
    let mut identity = fixture::identity();
    identity.manager = "npm".to_owned();
    identity.registry = "registry.npmjs.org".to_owned();
    let owner = identity.namespace().expect("package owner");
    let origin = fixture::origin(&identity);
    let language = ShippedLanguage::TypeScript.language();
    let path = ProjectPath::new("index.d.ts").expect("entry path");
    let manifest = ProjectPath::new("package.json").expect("manifest path");
    let files = [PackageSource::new(
        &path,
        "export type Copy<Original> = { [Key in keyof Original]: Original[Key] };\n",
    )];
    let metadata = [PackageSource::new(
        &manifest,
        r#"{"name":"beacon","version":"1.0.0","types":"./index.d.ts"}"#,
    )];
    let collect = |declarations| {
        let mut limits = ExactPackageLimits::new(2, 4096);
        if let Some(declarations) = declarations {
            limits = limits
                .with_declarations(declarations)
                .expect("declaration limit");
        }
        let input = ExactPackageInput::new(&owner, &language, &origin, &files, limits)
            .expect("complete source")
            .with_framework_context(&metadata, &[])
            .expect("npm manifest");
        PackageAnalyzer::analyze(input, 1)
            .expect("selected declarations")
            .into_parts()
            .0
    };
    let full = collect(None);
    let remaining = full
        .declarations
        .iter()
        .filter(|row| row.source != "Key")
        .collect::<Vec<_>>();
    assert_eq!(full.declarations.len(), remaining.len() + 1);
    let limit = u32::try_from(remaining.len()).expect("earlier declarations");
    let bounded = collect(Some(limit));
    assert_eq!(bounded.declarations.iter().collect::<Vec<_>>(), remaining);
}

#[test]
fn callable_type_rest_parameters_keep_their_written_signatures() {
    const REST_ONLY: &str = "    (...early: number[]): Reader;\n";
    const SOURCE: &str = concat!(
        "export type Reader = (input: string, ...restArgs: number[]) => number;\n",
        "export interface Route {\n",
        "    (...early: number[]): Reader;\n",
        "    (query: string, ...invokeArgs: string[]): Reader;\n",
        "    new (name: string, ...ctorArgs: number[]): Reader;\n",
        "}\n",
        "export type Factory = new (route: Reader, ...values: string[]) => Route;\n",
    );
    for (path, secondary) in [("index.d.ts", false), ("lib/worker.d.ts", true)] {
        let collect = |text: &str| {
            let manifest =
                r#"{"name":"beacon","version":"1.0.0","type":"module","types":"index.d.ts"}"#;
            let mut files = vec![(path, text)];
            if secondary {
                files.push(("index.d.ts", "export * from './lib/worker.js';"));
            }
            fixture::package_result_with_metadata(
                ShippedLanguage::TypeScript,
                files,
                None,
                Some(("package.json", manifest)),
            )
            .expect("checked declaration source")
            .into_parts()
            .0
        };
        let full = collect(SOURCE);
        let without = collect(&SOURCE.replace(REST_ONLY, ""));
        let identifier = |publication: &PackagePublication, name: &str| {
            let row = publication
                .declarations
                .iter()
                .find(|row| {
                    row.source == name && row.symbol.as_str().ends_with(&format!("/{name}"))
                })
                .expect("written parameter");
            assert_eq!(row.syntax_element_kind.as_deref(), Some("identifier"));
            let object = publication
                .objects
                .iter()
                .find(|object| object.fqdn.as_ref() == Some(&row.symbol))
                .expect("parameter object");
            assert!(object.kinds.contains(&SymbolKind::Parameter));
            row.symbol.clone()
        };
        for (plain, rest) in [
            ("input", "restArgs"),
            ("query", "invokeArgs"),
            ("name", "ctorArgs"),
            ("route", "values"),
        ] {
            let parameter = identifier(&full, plain);
            assert_eq!(parameter, identifier(&without, plain));
            let additional = identifier(&full, rest);
            assert_eq!(
                parameter
                    .as_str()
                    .rsplit_once('/')
                    .expect("written signature")
                    .0,
                additional
                    .as_str()
                    .rsplit_once('/')
                    .expect("written signature")
                    .0
            );
            assert!(
                full.edges
                    .iter()
                    .all(|edge| edge.to != additional || edge.kinds != [EdgeKind::Reads])
            );
        }
        let rest_only = identifier(&full, "early");
        let ordinary = identifier(&full, "query");
        assert_ne!(
            rest_only
                .as_str()
                .rsplit_once('/')
                .expect("rest-only signature")
                .0,
            ordinary
                .as_str()
                .rsplit_once('/')
                .expect("ordinary signature")
                .0
        );
    }
}

#[test]
fn callable_type_object_patterns_keep_their_written_bindings() {
    const PATTERN_ONLY: &str = "    ({ label, limit: amount }: Options): Reader;\n";
    const SOURCE: &str = concat!(
        "export interface Options { label: string; limit: number; }\n",
        "export type Reader = ({ label, limit: amount }: Options, ...items: number[]) => typeof label;\n",
        "export interface Router {\n",
        "    ({ label, limit: amount }: Options): Reader;\n",
        "    (...rates: number[]): Reader;\n",
        "    (key: string, { label }: Options): Reader;\n",
        "    new ({ limit }: Options): Reader;\n",
        "}\n",
        "export type Factory = new ({ label }: Options) => Reader;\n",
        "export declare const optional: ({ label, limit }?: Options) => Reader;\n",
        "export type Refused = ({ label = 'default', limit: { amount }, [lookup]: skipped }: Options) => string;\n",
    );
    for path in ["index.d.ts", "lib/worker.d.ts"] {
        let full = callable_object_pattern_publication(path, SOURCE);
        let without = callable_object_pattern_publication(path, &SOURCE.replace(PATTERN_ONLY, ""));
        let parameter = |publication: &PackagePublication, owner: &str, name: &str| {
            publication.declarations.iter().find_map(|row| {
                let id = row.symbol.as_str();
                (row.source == name
                    && id.contains(&format!("#{owner}/$signature"))
                    && id.ends_with(&format!("/{name}")))
                .then(|| row.symbol.clone())
            })
        };
        for (owner, name) in [("Reader", "items"), ("Router", "key"), ("Router", "rates")] {
            assert_eq!(
                parameter(&full, owner, name),
                parameter(&without, owner, name)
            );
            assert!(parameter(&full, owner, name).is_some());
        }
        let identifier = |owner: &str, name: &str, syntax: &str, tail: &str| {
            let row = full
                .declarations
                .iter()
                .find(|row| {
                    row.source == name
                        && row.source_complete
                        && row.syntax_element_kind.as_deref() == Some(syntax)
                        && row
                            .symbol
                            .as_str()
                            .contains(&format!("#{owner}/$signature"))
                        && row.symbol.as_str().ends_with(tail)
                })
                .expect("authored binding");
            assert!(full.objects.iter().any(|object| {
                object.fqdn.as_ref() == Some(&row.symbol)
                    && object.kinds.contains(&SymbolKind::Parameter)
            }));
            assert!(
                !full
                    .edges
                    .iter()
                    .any(|edge| { edge.to == row.symbol && edge.kinds == [EdgeKind::Reads] })
            );
            row.symbol.clone()
        };
        let name = identifier(
            "Reader",
            "label",
            "shorthand_property_identifier_pattern",
            "/label",
        );
        let rest = parameter(&full, "Reader", "items").expect("written rest formal");
        assert_eq!(
            name.as_str().rsplit_once('/').map(|parts| parts.0),
            rest.as_str().rsplit_once('/').map(|parts| parts.0)
        );
        identifier("Reader", "amount", "identifier", "/amount");
        identifier(
            "Router",
            "limit",
            "shorthand_property_identifier_pattern",
            "/limit",
        );
        identifier(
            "Factory",
            "label",
            "shorthand_property_identifier_pattern",
            "/label",
        );
        for (name, tail) in [("label", "/label"), ("limit", "/limit")] {
            identifier(
                "optional",
                name,
                "shorthand_property_identifier_pattern",
                tail,
            );
        }
        assert!(full.declarations.iter().any(|row| {
            row.source == "label: string" && row.symbol.as_str().ends_with("#Options/label")
        }));
        for withheld in ["label", "amount", "skipped"] {
            assert!(parameter(&full, "Refused", withheld).is_none());
        }
    }
}

fn callable_object_pattern_publication(path: &str, source: &str) -> PackagePublication {
    const MANIFEST: &str =
        r#"{"name":"beacon","version":"1.0.0","type":"module","types":"index.d.ts"}"#;
    let mut files = vec![(path, source)];
    if path != "index.d.ts" {
        files.push(("index.d.ts", "export * from './lib/worker.js';"));
    }
    let result = fixture::package_result_with_metadata(
        ShippedLanguage::TypeScript,
        files,
        None,
        Some(("package.json", MANIFEST)),
    )
    .expect("checked declaration source");
    result
        .publication()
        .validate_facts()
        .expect("valid authored declarations");
    result.into_parts().0
}
