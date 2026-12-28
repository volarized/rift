use std::sync::Arc;

use rift_protocol::query::{QUERY_MAX_RESULTS, QueryAnswer, QueryParams, QueryReadResult, RdfTerm};
use rift_protocol::read::ReadWarning;

use super::RiftMcp;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
async fn edge_inventories_keep_identified_pairs_beside_unestablished_captures() -> TestResult {
    let (_directory, server) = fixture().await?;
    let published = Arc::clone(&server.published.read().await.current);
    assert_unestablished_capture(&server).await?;
    let caller = super::tests::static_endpoint(&server, "caller").await?;
    let target = super::tests::static_endpoint(&server, "target").await?;
    for query in [
        "SELECT ?a ?b { ?a :calls ?b }".to_owned(),
        "SELECT ?a ?b { ?a :imports ?b }".to_owned(),
        "SELECT ?a ?b { ?a :extends ?b }".to_owned(),
        "SELECT ?a ?b { ?a :reads|:writes ?b }".to_owned(),
        "SELECT ?a ?b { ?a :hasType ?b }".to_owned(),
        "SELECT ?a ?b { ?a :references ?b }".to_owned(),
        format!("ASK {{ <{caller}> :calls <{target}> }}"),
        format!("SELECT ?b {{ <{caller}> :calls ?b }}"),
        format!("SELECT ?a {{ ?a :references <{target}> }}"),
    ] {
        let result = server
            .graph_query(QueryParams {
                context: rift_protocol::identity::SymbolNamespace::Local,
                query: query.clone(),
                ..Default::default()
            })
            .await
            .map_err(|error| format!("{error:?}"))?
            .0
            .result;
        let QueryReadResult::Results(answer) = result else {
            return Err(format!("{query}: {result:?}").into());
        };
        assert!(
            matches!(&answer.answer,
            QueryAnswer::Bindings { bindings, .. } if !bindings.is_empty())
                || matches!(&answer.answer, QueryAnswer::Boolean { value: true }),
            "{query}: {answer:?}"
        );
        assert!(
            answer.warnings.iter().any(|warning| matches!(warning,
            ReadWarning::EdgeCoverageMissing { detail, .. }
                if detail.contains("identities: 1;"))),
            "{query}: {:?}",
            answer.warnings
        );
    }
    let input = published.reads.local_search_view_input()?;
    let (seeds, coverage) = input.inventory_seeds()?;
    assert_eq!(input.semantic_seeds()?, (seeds, coverage));
    assert_eq!(coverage, rift_server::InventoryCoverage::Complete);
    Ok(())
}

/// `text` with each `@variable:name@` as a constant name, or as a filter on the name the
/// variable has, which reads the whole inventory.
fn named_query(text: &str, constant: bool) -> String {
    text.split('@')
        .enumerate()
        .map(
            |(position, part)| match part.split_once(':').filter(|_| position % 2 == 1) {
                Some((variable, name)) if constant => format!("?{variable} :name '{name}'"),
                Some((variable, name)) => {
                    format!("?{variable} :name ?n{position} . FILTER (?n{position} = '{name}')")
                }
                None => part.to_owned(),
            },
        )
        .collect()
}

/// Calls between modules and from a package of the workspace, names several modules declare,
/// a function whose address a package has too, and a call of a package's function.
async fn named_fixture() -> TestResult<(tempfile::TempDir, RiftMcp)> {
    let directory = tempfile::tempdir()?;
    crate::server::hermetic_workspace(directory.path(), "[global]\nenabled = false\n")?;
    for (path, text) in [
        (
            "package.json",
            r#"{"name":"fixture","version":"1.0.0","dependencies":{"lib":"1.0.0","ext":"1.0.0"}}"#,
        ),
        (
            "packages/tool/package.json",
            r#"{"name":"tool","version":"1.0.0"}"#,
        ),
        (
            "packages/tool/index.mjs",
            "import { leaf } from '../../leaf.mjs';\nexport function same() { leaf(); }\n",
        ),
        (
            "one.mjs",
            "import { leaf } from './leaf.mjs';\nexport function same() { leaf(); }\n",
        ),
        (
            "outer.mjs",
            "import { tool } from 'ext';\nexport function outer() { tool(); }\n",
        ),
        (
            "leaf.mjs",
            "export function leaf() {}\nexport class Shape {}\n",
        ),
        ("twin.mjs", "export function leaf() {}\nleaf();\n"),
        (
            "mid.mjs",
            "import { leaf } from './leaf.mjs';\nexport function mid() { leaf(); }\nexport function again() { mid(); leaf(); again(); }\n",
        ),
        (
            "app.mjs",
            "import { Shape } from './leaf.mjs';\nimport { mid, again } from './mid.mjs';\nexport class Ring extends Shape {}\nexport function run() { mid(); again(); }\n",
        ),
        ("lib.mjs", "export function load() {}\n"),
        (
            "near.mjs",
            "import { load } from './lib.mjs';\nexport function near() { load(); }\n",
        ),
        (
            "far.mjs",
            "import { load } from 'lib';\nexport function far() { load(); }\n",
        ),
    ] {
        let path = directory.path().join(path);
        std::fs::create_dir_all(path.parent().ok_or("a file lies in a folder")?)?;
        std::fs::write(path, text)?;
    }
    let root = directory.path().canonicalize()?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    Ok((directory, server))
}

/// All rows of `query`, sorted unless it orders them, and the warnings of its answer. A true
/// `ASK` is one row.
async fn answered(server: &RiftMcp, query: &str) -> TestResult<(Vec<String>, Vec<ReadWarning>)> {
    let result = server
        .graph_query(QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            query: query.to_owned(),
            max_results: QUERY_MAX_RESULTS,
            ..Default::default()
        })
        .await
        .map_err(|error| format!("{query}: {error:?}"))?
        .0
        .result;
    let QueryReadResult::Results(result) = result else {
        return Err(format!("{query}: {result:?}").into());
    };
    // A page shows any part of the rows, so it can't be compared.
    if let Some(cut) = result.pagination.filter(|pagination| pagination.pages > 1) {
        return Err(format!("{query}: {cut:?}").into());
    }
    let mut rows = match &result.answer {
        QueryAnswer::Bindings { bindings, .. } => bindings
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<Vec<_>, _>>()?,
        QueryAnswer::Boolean { value } => value.then(|| "true".to_owned()).into_iter().collect(),
        answer @ QueryAnswer::Graph { .. } => {
            return Err(format!("{query}: {answer:?}").into());
        }
    };
    // Without `ORDER BY` the evaluator gives the rows in no fixed order.
    if !query.contains("ORDER BY") {
        rows.sort();
    }
    Ok((rows, result.warnings))
}

#[tokio::test]
async fn queries_by_constant_names_answer_as_the_whole_inventory_does() -> TestResult {
    use rift_search::sparql::{GraphLimits, GraphQuery};

    let (_directory, server) = named_fixture().await?;
    for (text, rows) in [
        ("SELECT ?a ?b { ?a :calls ?b . @b:leaf@ }", true),
        ("SELECT ?a ?b { ?a :calls ?b . @a:run@ . @b:mid@ }", true),
        ("SELECT ?a ?b { ?a :calls ?b . @a:again@ }", true),
        ("SELECT ?a ?b { ?a :calls ?b . @b:missing@ }", false),
        ("SELECT ?a ?b { ?a :calls ?b . @a:mid@ . @b:run@ }", false),
        ("SELECT ?a ?b { ?a :calls ?b . @b:load@ }", true),
        ("SELECT ?a ?b { ?a :references ?b . @b:Shape@ }", true),
        ("SELECT ?a ?b { ?a :extends ?b . @b:Shape@ }", true),
        (
            "SELECT ?a ?k ?l { ?a a :Symbol; :kind ?k; :language ?l; :calls ?b . @a:mid@ }",
            true,
        ),
        (
            "SELECT ?a ?b { ?a a :Symbol . @a:leaf@ OPTIONAL { ?a :calls ?b . @b:mid@ } }",
            true,
        ),
        (
            "SELECT ?a ?b { ?a a :Symbol . @a:again@ OPTIONAL { ?a :calls ?b . @b:missing@ } }",
            true,
        ),
        (
            "SELECT ?a ?b { { ?a :calls ?b . @b:mid@ } UNION { ?a :extends ?b . @a:Ring@ } UNION { ?a :calls ?b . @b:missing@ } }",
            true,
        ),
        (
            "SELECT ?a { ?a :calls ?b . @b:mid@ MINUS { ?a :calls ?c . @c:leaf@ } }",
            true,
        ),
        (
            "SELECT ?a ?b { ?a :calls ?b . @a:again@ FILTER (?a != ?b) }",
            true,
        ),
        (
            "SELECT ?a ?c { { ?a :calls ?b . @b:mid@ } { ?b :calls ?c . @c:leaf@ } }",
            true,
        ),
        (
            "SELECT ?b (COUNT(?a) AS ?n) { ?a :calls ?b . @b:leaf@ } GROUP BY ?b",
            true,
        ),
        (
            "SELECT ?a ?b { ?a :calls ?b . @b:leaf@ } ORDER BY DESC(?a) ?b LIMIT 1 OFFSET 1",
            true,
        ),
        // The other end of an edge shows its facts.
        ("SELECT ?a ?n { ?a :calls ?b; :name ?n . @b:leaf@ }", true),
        (
            "SELECT ?a ?n ?k ?l ?r { ?a a :Symbol; :calls ?b; :name ?n; :kind ?k; :language ?l; :revision ?r . @b:leaf@ }",
            true,
        ),
        (
            "SELECT ?a ?n { ?a :calls ?b; :name ?n . @b:missing@ }",
            false,
        ),
        ("SELECT ?a ?n { ?a :calls ?b; :name ?n . @b:load@ }", true),
        (
            "SELECT ?b ?n { ?a :calls ?b . ?b :name ?n . @a:again@ }",
            true,
        ),
        (
            "SELECT ?a ?b ?n { ?a :calls ?b . ?b :name ?n . @a:same@ }",
            true,
        ),
        // The inventory holds no name of a package's function.
        (
            "SELECT ?b ?n { ?a :calls ?b . ?b :name ?n . @a:outer@ }",
            false,
        ),
        ("SELECT ?b { ?a :calls ?b . @a:outer@ }", true),
        (
            "SELECT ?n (COUNT(?a) AS ?callers) { ?a :calls ?b; :name ?n . @b:leaf@ } GROUP BY ?n",
            true,
        ),
        (
            "SELECT ?a ?n { ?a :calls ?b; :name ?n . @b:leaf@ } ORDER BY ?n DESC(?a) LIMIT 3",
            true,
        ),
        ("ASK { ?a :calls ?b . @a:run@ . @b:again@ }", true),
        ("ASK { ?a :calls ?b . @b:missing@ }", false),
    ] {
        let mut answers = Vec::new();
        for constant in [true, false] {
            let query = named_query(text, constant);
            let parsed = GraphQuery::parse(&query, &GraphLimits::default())?;
            assert_eq!(parsed.constant_names().is_some(), constant, "{query}");
            let answer = answered(&server, &query).await?;
            assert_eq!(!answer.0.is_empty(), rows, "{query}");
            answers.push(answer);
        }
        assert_eq!(answers[0], answers[1], "{text}");
    }
    Ok(())
}

/// Every call the graph lists has its place, also one of a package or of the standard library.
#[tokio::test]
async fn every_call_has_its_place() -> TestResult {
    let (_directory, scripts) = named_fixture().await?;
    let directory = tempfile::tempdir()?;
    crate::server::hermetic_workspace(directory.path(), "[global]\nenabled = false\n")?;
    std::fs::write(
        directory.path().join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
    )?;
    std::fs::write(
        directory.path().join("lib.rs"),
        "pub fn run() { std::mem::drop(near()); }\nfn near() {}\n",
    )?;
    let root = directory.path().canonicalize()?;
    let limits = rift_index::WorkspaceIndexLimits::default();
    let rust = RiftMcp::build_settled(&root, limits).await?;
    for (server, outside) in [
        (&scripts, "rift://symbol/javascript/ext#tool"),
        (&rust, "rift://symbol/rust/std/mem#drop"),
    ] {
        let (calls, _) = answered(server, "SELECT DISTINCT ?f ?t { ?f :calls ?t }").await?;
        assert!(calls.iter().any(|row| row.contains(outside)), "{calls:?}");
        let placed = "SELECT DISTINCT ?f ?t { ?r rdf:reifies <<( ?f :calls ?t )>>; :occurrence ?o . \
                      ?o :unit ?u; :start ?a }";
        assert_eq!(answered(server, placed).await?.0, calls, "{outside}");
    }
    Ok(())
}

/// A pattern that only symbols match answers the same rows with and without their class.
#[tokio::test]
async fn patterns_of_symbols_answer_the_same_rows_without_their_class() -> TestResult {
    let (_directory, server) = named_fixture().await?;
    let again = super::tests::static_endpoint(&server, "again").await?;
    for (text, rows) in [
        ("SELECT * { @ ?s :name 'again' }", 1),
        ("SELECT * { @ ?s :name 'again'; :kind ?k }", 1),
        ("SELECT * { @ ?s :name 'again'; :kind 'class' }", 0),
        ("SELECT * { @ ?s :name 'again'; :language ?l }", 1),
        ("SELECT * { @ ?s :name 'again'; :revision ?r }", 1),
        ("SELECT * { @ ?s :name 'again'; :kind ?k; :calls ?t }", 3),
        (
            "SELECT * { ?s :name 'again'; :calls ?t . @t ?t :kind ?k }",
            3,
        ),
        ("SELECT * { ?s :calls ?t . @t ?t :kind ?k; :name 'mid' }", 2),
        ("SELECT * { @ ?s :kind ?k; :extends ?t }", 1),
        ("SELECT * { @ ?s :name 'leaf'; :kind ?k; :usages ?u }", 7),
        (
            "SELECT * { @ ?s :name 'again' OPTIONAL { ?s :kind ?k } }",
            1,
        ),
        (
            "SELECT * { { @ ?s :name 'again'; :kind ?k } UNION { @ ?s :name 'mid'; :kind ?k } }",
            2,
        ),
        (
            "SELECT * { @ ?s :name 'again' FILTER EXISTS { ?s :kind 'function' } }",
            1,
        ),
        (
            "SELECT * { @ ?s :name 'again' FILTER NOT EXISTS { ?s :language ?l } }",
            0,
        ),
        (
            "SELECT * { ?s :name 'again' { ?s :revision ?r OPTIONAL { @ ?s :kind ?k } } }",
            1,
        ),
        (
            "SELECT * { ?s :name 'again' { ?s :revision ?r MINUS { @ ?s :kind 'class' } } }",
            1,
        ),
        (
            "SELECT * { ?s :name 'again' { ?s :revision ?r MINUS { @ ?s :kind 'function' } } }",
            0,
        ),
        (
            "SELECT * { ?s :name 'again' { ?s :revision ?r FILTER EXISTS { @ ?s :kind 'function' } } }",
            1,
        ),
        (
            "SELECT * { ?s :name 'again' { ?s :revision ?r FILTER NOT EXISTS { @ ?s :kind 'function' } } }",
            0,
        ),
        (
            "SELECT * { ?s :name 'again' \
             { ?s :revision ?r BIND(EXISTS { @ ?s :kind 'function' } AS ?f) } }",
            1,
        ),
        (
            "SELECT * { ?s :name 'again' { SELECT ?s (COUNT(?k) AS ?n) \
             { ?s :revision ?r OPTIONAL { @ ?s :kind ?k } } GROUP BY ?s } }",
            1,
        ),
        ("SELECT * { @s <SYMBOL> :kind ?k }", 1),
        (
            "SELECT * { @s <SYMBOL> :kind ?k; :language ?l; :calls ?t }",
            3,
        ),
        ("SELECT * { VALUES ?s { <SYMBOL> } @ ?s :kind ?k }", 1),
    ] {
        let mut answers = Vec::new();
        for class in [true, false] {
            let state = |subject: &str| {
                if class {
                    format!("{subject} a :Symbol .")
                } else {
                    String::new()
                }
            };
            let query = text
                .replace("@t", &state("?t"))
                .replace("@s", &state("<SYMBOL>"))
                .replace('@', &state("?s"))
                .replace("SYMBOL>", &format!("{again}>"));
            answers.push(answered(&server, &query).await?.0);
        }
        assert_eq!(answers[0], answers[1], "{text}");
        assert_eq!(answers[1].len(), rows, "{text}: {:?}", answers[1]);
    }
    Ok(())
}

/// A query for calls alone answers what it answers when the class of the callers, which every
/// caller has, makes it read the uses of every kind.
#[tokio::test]
async fn queries_for_calls_alone_answer_as_every_kind_of_use_does() -> TestResult {
    use rift_search::sparql::{GraphLimits, GraphQuery};

    let (_directory, server) = named_fixture().await?;
    for text in [
        "SELECT ?a ?b { @ ?a :calls ?b }",
        "SELECT ?a ?n ?m { @ ?a :calls ?b; :name ?n . ?b :name ?m }",
        "SELECT ?a ?b { @ ?a :calls+ ?b }",
        "SELECT ?a ?c { @ ?a :calls ?b OPTIONAL { ?b :calls ?c } }",
        "SELECT ?a ?b { @ ?a :calls ?b FILTER NOT EXISTS { ?b :calls ?c } }",
        "SELECT ?b (COUNT(?a) AS ?n) { @ ?a :calls ?b } GROUP BY ?b",
        "SELECT ?a ?b { @ ?a :calls ?b } ORDER BY ?a ?b LIMIT 3 OFFSET 1",
    ] {
        let mut answers = Vec::new();
        for (class, alone) in [("", true), ("?a a :Symbol .", false)] {
            let query = text.replace('@', class);
            let parsed = GraphQuery::parse(&query, &GraphLimits::default())?;
            let required = parsed.semantic_inventory().ok_or("inventory")?;
            assert_eq!(required.edge_kinds().is_some(), alone, "{query}");
            let (rows, _) = answered(&server, &query).await?;
            assert!(!rows.is_empty(), "{query}");
            answers.push(rows);
        }
        assert_eq!(answers[0], answers[1], "{text}");
    }
    Ok(())
}

/// A module that another file declares by `declare module` is one candidate of its uses: their
/// count is answered, and many such modules leave a query for all calls within its bounds.
#[tokio::test]
async fn uses_of_modules_another_file_declares_are_answered() -> TestResult {
    use std::fmt::Write as _;

    for modules in [1, 7] {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "[global]\nenabled = false\n")?;
        let source = directory.path().join("src");
        std::fs::create_dir_all(&source)?;
        std::fs::write(
            directory.path().join("package.json"),
            r#"{"name":"room","version":"1.0.0","type":"module"}"#,
        )?;
        let (mut functions, mut imports) = (String::new(), String::new());
        let (mut added, mut calls) = (String::from("export {};\n"), String::new());
        for module in 0..modules {
            writeln!(functions, "export function make{module}() {{}}")?;
            writeln!(imports, "import {{ make{module} }} from './index{module}';")?;
            writeln!(
                added,
                "declare module './index{module}' {{ export interface Claimed {{ fifth: number; }} }}"
            )?;
            write!(calls, "make{module}(); ")?;
            std::fs::write(
                source.join(format!("index{module}.ts")),
                format!("export {{ make{module} }} from './a';\n"),
            )?;
        }
        std::fs::write(source.join("a.ts"), functions)?;
        std::fs::write(source.join("adds.ts"), added)?;
        std::fs::write(
            source.join("use.ts"),
            format!("{imports}export function read() {{ {calls}}}\n"),
        )?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let (rows, _) = answered(&server, "SELECT ?a ?b { ?a :calls ?b }").await?;
        assert_eq!(rows.len(), modules, "{rows:?}");
        // Each module re-exports a name from `a.ts`, and `use.ts` imports it and calls it.
        let (listed, _) = answered(&server, "SELECT ?o { ?o a :Occurrence }").await?;
        assert!(listed.len() > modules * 4, "{listed:?}");
        for query in [
            "SELECT (COUNT(*) AS ?n) { ?o a :Occurrence }",
            "SELECT (COUNT(*) AS ?n) { ?t :usages ?o }",
        ] {
            let (rows, _) = answered(&server, query).await?;
            let count = format!("\"value\":\"{}\"", listed.len());
            assert!(
                rows.len() == 1 && rows[0].contains(&count),
                "{query}: {rows:?}"
            );
        }
    }
    Ok(())
}

/// Captured facts remain available to aggregates beside an unreadable declaration.
#[tokio::test]
async fn edge_inventory_aggregates_keep_captured_facts() -> TestResult {
    let (_directory, server) = fixture().await?;
    assert_unestablished_capture(&server).await?;
    let target = super::tests::static_endpoint(&server, "target").await?;
    for query in [
        "SELECT (COUNT(?b) AS ?n) { ?a :calls ?b }".to_owned(),
        "SELECT (COUNT(?b) AS ?n) { ?a :references ?b }".to_owned(),
        "SELECT ?a (COUNT(?b) AS ?n) { ?a :imports ?b } GROUP BY ?a".to_owned(),
        format!("SELECT ?a ?b {{ ?a :calls <{target}> OPTIONAL {{ ?a :extends ?b }} }}"),
    ] {
        let result = server
            .graph_query(QueryParams {
                context: rift_protocol::identity::SymbolNamespace::Local,
                query: query.clone(),
                ..Default::default()
            })
            .await
            .map_err(|error| format!("{error:?}"))?
            .0
            .result;
        let QueryReadResult::Results(answer) = result else {
            return Err(format!("{query}: {result:?}").into());
        };
        let QueryAnswer::Bindings { bindings, .. } = answer.answer else {
            return Err(format!("expected bindings: {query}").into());
        };
        assert!(!bindings.is_empty(), "{query}");
    }
    Ok(())
}

async fn assert_unestablished_capture(server: &RiftMcp) -> TestResult {
    let broken = server
        .graph_query(QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            query: "SELECT ?s { ?s a :Symbol; :name 'Broken' }".to_owned(),
            ..Default::default()
        })
        .await
        .map_err(|error| format!("{error:?}"))?
        .0
        .result;
    assert!(
        matches!(&broken, QueryReadResult::Results(answer)
        if matches!(&answer.answer, QueryAnswer::Bindings { bindings, .. }
            if bindings.len() == 1 && matches!(bindings[0].get("s"), Some(RdfTerm::BlankNode { .. })))),
        "the unreadable declaration has no identity: {broken:?}"
    );
    Ok(())
}

async fn fixture() -> TestResult<(tempfile::TempDir, RiftMcp)> {
    let directory = tempfile::tempdir()?;
    crate::server::hermetic_workspace(directory.path(), "")?;
    std::fs::write(
        directory.path().join("package.json"),
        r#"{"name":"beacon"}"#,
    )?;
    std::fs::write(
        directory.path().join("broken.ts"),
        // A declaration whose own value is unreadable keeps no identity.
        "export const Broken = { value: (globalThis as any)?.value ?? }\n",
    )?;
    std::fs::write(
        directory.path().join("helper.ts"),
        "export class Base { value: number = 1; }\nexport function target() {}\n",
    )?;
    std::fs::write(
        directory.path().join("index.ts"),
        "import { Base, target } from './helper';\n\
         export class Child extends Base {}\n\
         export function caller(input: Base) { target(); return input.value; }\n",
    )?;
    let root = directory.path().canonicalize()?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    Ok((directory, server))
}
