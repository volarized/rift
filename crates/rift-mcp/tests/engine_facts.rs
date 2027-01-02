//! Facts a language engine adds to static analysis, per language and per edge kind.
//!
//! Each fixture holds sites whose target static analysis cannot name from the written
//! source alone: a receiver typed by a list element, a callback parameter typed by the
//! array it runs over, an inferred return or object type, a closure parameter typed
//! through an iterator, an implementation selected by the expected type. The suite serves
//! every fixture twice, without and with an engine, and states one rule in numbers: calls,
//! references and type uses hold more facts with the engine wherever the fixture holds such
//! a site, no static fact leaves the answer, heritage and structural edges stay equal, and
//! every fact the engine adds names that engine as its provider.
//!
//! Python runs the embedded `ty` engine. TypeScript and Rust replay answers recorded from
//! typescript-language-server and rust-analyzer for these exact fixture bytes
//! (`fixtures/engine_facts/*/recorded.sh`), so the default tier installs neither program. A
//! request the recording does not hold answers `null`. The `live_` cases drive the real
//! servers under `RIFT_ENGINE_LIVE` and check the same rule without the recorded counts.

#[cfg(unix)]
use crate::fake_engine;
use crate::live_engine_gate;
#[cfg(unix)]
use crate::typescript_install;
use crate::workspace_client;

use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::fmt::Write as _;

use rift_protocol::query::QueryParams;
use serde_json::Value;
use workspace_client::{TestResult, query, query_after_population, served_workspace};

type Client = rmcp::service::RunningService<rmcp::RoleClient, ()>;
type Pair = (String, String);

/// Edge kinds an engine can add to: the SPARQL predicate and the `:kinds` value its edge
/// records carry.
const ENGINE_KINDS: [(&str, &str); 5] = [
    ("calls", "calls"),
    ("references", "references"),
    ("hasType", "has_type"),
    ("extends", "extends"),
    ("implements", "implements"),
];

/// Edge kinds static analysis alone establishes: an engine neither adds nor removes one.
const STRUCTURAL_KINDS: [&str; 5] = ["contains", "imports", "reads", "writes", "overrides"];

/// Reads one live answer may take while its engine loads the fixture, one second apart:
/// below the 60 seconds a test has, so a slow load fails with its own message.
const LIVE_ATTEMPTS: usize = 45;

const PYTHON_FILES: &[(&str, &str)] = &[
    (
        "pyproject.toml",
        include_str!("fixtures/engine_facts/python/pyproject.toml"),
    ),
    (
        "shapes.py",
        include_str!("fixtures/engine_facts/python/shapes.py"),
    ),
    (
        "main.py",
        include_str!("fixtures/engine_facts/python/main.py"),
    ),
];
const PYTHON_OWNER: &str = "rift://symbol/python/";
const PYTHON_EMBEDDED: &str = "[languages.python.lsp]\nembedded = \"ty\"\n";
const PYTHON_LIVE: &str =
    "[languages.python.lsp]\ncommand = [\"uvx\", \"ty@0.0.103\", \"server\"]\n";

#[cfg(unix)]
const TYPESCRIPT_SOURCES: &[(&str, &str)] = &[
    (
        "tsconfig.json",
        include_str!("fixtures/engine_facts/typescript/tsconfig.json"),
    ),
    (
        "src/shapes.ts",
        include_str!("fixtures/engine_facts/typescript/src/shapes.ts"),
    ),
    (
        "src/main.ts",
        include_str!("fixtures/engine_facts/typescript/src/main.ts"),
    ),
];
#[cfg(unix)]
const TYPESCRIPT_PACKAGE: (&str, &str) = (
    "package.json",
    include_str!("fixtures/engine_facts/typescript/package.json"),
);
#[cfg(unix)]
const TYPESCRIPT_OWNER: &str = "rift://symbol/typescript/src/";
/// The live server's packages are installed into the workspace and left out of the index.
#[cfg(unix)]
const TYPESCRIPT_LIVE_SOURCES: &str = "[source]\nexclude = [\"node_modules/**\"]\n";
#[cfg(unix)]
const TYPESCRIPT_RECORDED: &str = include_str!("fixtures/engine_facts/typescript/recorded.sh");

const RUST_FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        include_str!("fixtures/engine_facts/rust/Cargo.toml"),
    ),
    (
        "src/lib.rs",
        include_str!("fixtures/engine_facts/rust/src/lib.rs"),
    ),
];
const RUST_OWNER: &str = "rift://symbol/rust/fixture#";
#[cfg(unix)]
const RUST_RECORDED: &str = include_str!("fixtures/engine_facts/rust/recorded.sh");
const RUST_LIVE: &str =
    "[languages.rust.lsp]\ncommand = [\"rustup\", \"run\", \"1.98\", \"rust-analyzer\"]\n";

/// The facts one served workspace answers: per engine-capable kind each pair with the
/// providers its edge records name, and per structural kind its pairs.
#[derive(Debug, Default)]
struct Facts {
    edges: BTreeMap<&'static str, BTreeMap<Pair, BTreeSet<String>>>,
    structural: BTreeMap<&'static str, BTreeSet<Pair>>,
}

impl Facts {
    fn pairs(&self, kind: &str) -> BTreeSet<&Pair> {
        self.edges
            .get(kind)
            .map(|pairs| pairs.keys().collect())
            .unwrap_or_default()
    }

    fn providers(&self, kind: &str, from: &str, to: &str) -> Vec<&str> {
        self.edges
            .get(kind)
            .and_then(|pairs| pairs.get(&(from.to_owned(), to.to_owned())))
            .map(|providers| providers.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }
}

/// Reads observed rows; a typed no-results answer contributes no observed facts.
async fn select(client: &Client, text: String) -> TestResult<Vec<Value>> {
    let answer = query_after_population(
        client,
        &QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            query: text,
            max_results: 1000,
            ..Default::default()
        },
    )
    .await?;
    if answer["outcome"] == "unavailable" && answer["reason"] == "no_results_found" {
        return Ok(Vec::new());
    }
    Ok(query::rows(&answer)?.to_vec())
}

fn endpoint(row: &Value, field: &str, owner: &str) -> TestResult<Option<String>> {
    if row[field]["type"] != "iri" {
        return Ok(None);
    }
    let identity = query::iri(row, field)?;
    Ok(Some(
        identity.strip_prefix(owner).unwrap_or(identity).to_owned(),
    ))
}

/// Reads every engine-capable and structural kind through the whole inventory.
///
/// Each engine-capable kind is read twice: once as plain pairs, the facts an agent reads,
/// and once through its edge records, which name the provider of each fact.
async fn facts(client: &Client, owner: &str) -> TestResult<Facts> {
    let mut read = Facts::default();
    for (predicate, kind) in ENGINE_KINDS {
        let plain = select(
            client,
            format!("SELECT ?s ?t WHERE {{ ?s :{predicate} ?t }}"),
        )
        .await?;
        let mut pairs = BTreeMap::new();
        for row in &plain {
            if let (Some(from), Some(to)) = (endpoint(row, "s", owner)?, endpoint(row, "t", owner)?)
            {
                pairs.insert((from, to), BTreeSet::new());
            }
        }
        let records = select(
            client,
            format!(
                "SELECT DISTINCT ?s ?t ?p WHERE {{ ?s :{predicate} ?t . ?e a :Edge; :from ?s; \
                 :to ?t; :kinds :{kind}; :provider ?p }}"
            ),
        )
        .await?;
        for row in &records {
            if let (Some(from), Some(to)) = (endpoint(row, "s", owner)?, endpoint(row, "t", owner)?)
            {
                let provider = query::literal(row, "p")?.to_owned();
                pairs
                    .get_mut(&(from.clone(), to.clone()))
                    .ok_or_else(|| {
                        format!("{predicate}: an edge record {from} -> {to} has no plain fact")
                    })?
                    .insert(provider);
            }
        }
        read.edges.insert(predicate, pairs);
    }
    for predicate in STRUCTURAL_KINDS {
        let plain = select(
            client,
            format!("SELECT ?s ?t WHERE {{ ?s :{predicate} ?t }}"),
        )
        .await?;
        let mut pairs = BTreeSet::new();
        for row in &plain {
            if let (Some(from), Some(to)) = (endpoint(row, "s", owner)?, endpoint(row, "t", owner)?)
            {
                pairs.insert((from, to));
            }
        }
        read.structural.insert(predicate, pairs);
    }
    Ok(read)
}

/// Serves `files` and reads their facts, with the engine `configuration` names when given.
async fn served_facts(
    files: &[(&str, &str)],
    configuration: Option<String>,
    owner: &str,
) -> TestResult<Facts> {
    let (_directory, client, server_task) = served_workspace(files, configuration).await?;
    let read = facts(&client, owner).await;
    client.cancel().await?;
    server_task.await?;
    read
}

/// Waits until a live engine answers the call inventory, then reads the facts.
async fn live_facts(client: &Client, owner: &str) -> TestResult<Facts> {
    for _attempt in 0..LIVE_ATTEMPTS {
        let (answer, warnings) = workspace_client::populated_answer(
            client,
            "search",
            &serde_json::json!({"query":"SELECT ?s ?t WHERE { ?s :calls ?t }"}),
        )
        .await?;
        assert!(answer.get("warnings").is_none());
        let loading = warnings.iter().any(|warning| {
            warning["code"] == "engine_analysis_unavailable"
                && warning["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains("analyzing"))
        });
        if !loading {
            return facts(client, owner).await;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    Err("the live engine was still analyzing after every attempt".into())
}

/// Checks the rule every engine answer keeps against the static answer of the same
/// sources, and returns `(kind, static facts, engine facts)` per engine-capable kind.
///
/// - No static fact leaves the answer.
/// - Each fact the engine adds names `provider` alone.
/// - Structural kinds are equal.
fn assert_engine_rule(
    static_facts: &Facts,
    engine: &Facts,
    provider: &str,
) -> Vec<(&'static str, usize, usize)> {
    let mut counts = Vec::new();
    for (predicate, _) in ENGINE_KINDS {
        let held = static_facts.pairs(predicate);
        let answered = engine.pairs(predicate);
        let lost: Vec<_> = held.difference(&answered).collect();
        assert!(
            lost.is_empty(),
            "{predicate}: the engine answer lost static facts {lost:?}"
        );
        for pair in answered.difference(&held) {
            assert_eq!(
                engine.providers(predicate, &pair.0, &pair.1),
                [provider],
                "{predicate}: {pair:?} is absent from the static answer, so the engine alone \
                 provides it"
            );
        }
        counts.push((predicate, held.len(), answered.len()));
    }
    for predicate in STRUCTURAL_KINDS {
        assert_eq!(
            static_facts.structural.get(predicate),
            engine.structural.get(predicate),
            "{predicate}: an engine neither adds nor removes a structural edge"
        );
    }
    counts
}

/// Requires more engine facts than static facts for each of `kinds`.
fn assert_more(counts: &[(&'static str, usize, usize)], kinds: &[&str]) {
    for (predicate, held, answered) in counts {
        if kinds.contains(predicate) {
            assert!(
                answered > held,
                "{predicate}: the engine answer holds {answered} facts, the static answer {held}"
            );
        }
    }
}

/// The embedded Python engine types the element of a list literal and the receiver a list
/// method returns, so two calls of `area` join the static calls; every static call stays.
/// Static resolution also follows the class returned by `make` to the call in `total`.
#[tokio::test]
async fn python_embedded_engine_adds_facts_to_the_static_answer() -> TestResult {
    let static_facts = served_facts(PYTHON_FILES, None, PYTHON_OWNER).await?;
    let engine = served_facts(PYTHON_FILES, Some(PYTHON_EMBEDDED.to_owned()), PYTHON_OWNER).await?;
    let counts = assert_engine_rule(&static_facts, &engine, "engine");
    assert_eq!(
        counts,
        [
            ("calls", 10, 15),
            ("references", 23, 31),
            ("hasType", 10, 10),
            ("extends", 2, 2),
            ("implements", 0, 0),
        ]
    );
    assert_more(&counts, &["calls", "references"]);
    let module_import = ("main".to_owned(), "shapes".to_owned());
    assert!(static_facts.structural["imports"].contains(&module_import));
    assert!(static_facts.pairs("references").contains(&module_import));
    for (from, to) in [
        ("main#each", "shapes#Square/area"),
        ("main#chained", "shapes#Circle/area"),
    ] {
        assert_eq!(engine.providers("calls", from, to), ["engine"]);
        assert_eq!(engine.providers("references", from, to), ["engine"]);
    }
    assert_eq!(
        engine.providers("calls", "main#total", "shapes#Square/area"),
        ["static"]
    );
    assert!(
        static_facts
            .pairs("references")
            .contains(&("main#total".to_owned(), "shapes#Square/area".to_owned()))
    );
    assert_eq!(
        engine.providers("calls", "main#each", "shapes#Square"),
        ["engine", "static"],
        "a call both analyses establish names both"
    );
    for class in ["shapes#Square", "shapes#Circle"] {
        assert_eq!(
            engine.providers("extends", class, "shapes#Shape"),
            ["engine", "static"]
        );
        assert_eq!(
            engine.providers("hasType", class, "shapes#Shape"),
            ["engine", "static"]
        );
    }
    Ok(())
}

/// The recorded TypeScript server types an object literal member, a loop variable and
/// an array callback parameter. Static resolution also follows the inferred return
/// value in `total`. The engine adds the inferred types of five bindings.
#[cfg(unix)]
#[tokio::test]
async fn typescript_recorded_server_adds_facts_to_the_static_answer() -> TestResult {
    let mut files = TYPESCRIPT_SOURCES.to_vec();
    files.push(TYPESCRIPT_PACKAGE);
    let engine_directory = tempfile::tempdir()?;
    let configuration = recorded_engine(
        engine_directory.path(),
        TYPESCRIPT_RECORDED,
        &["typescript"],
    )?;
    let static_facts = served_facts(&files, None, TYPESCRIPT_OWNER).await?;
    let engine = served_facts(&files, Some(configuration), TYPESCRIPT_OWNER).await?;
    let counts = assert_engine_rule(&static_facts, &engine, "lsp");
    assert_eq!(
        counts,
        [
            ("calls", 7, 13),
            // The static answer reads the `for...of` binding `shape` in `each` too.
            ("references", 20, 23),
            ("hasType", 2, 7),
            ("extends", 0, 0),
            ("implements", 2, 2),
        ]
    );
    assert_more(&counts, &["calls", "references", "hasType"]);
    for (from, to) in [
        ("main#each", "shapes#Square/area"),
        ("main#lookup", "shapes#Circle/area"),
        ("main#mapped", "shapes#Circle/area"),
    ] {
        assert_eq!(engine.providers("calls", from, to), ["lsp"]);
        assert_eq!(
            engine.providers("references", from, to),
            ["lsp"],
            "a reference from another file is resolved in its opened document"
        );
    }
    assert_eq!(
        engine.providers("calls", "main#total", "shapes#Square/area"),
        ["lsp", "static"]
    );
    assert_eq!(
        engine.providers("references", "main#total", "shapes#Square/area"),
        ["lsp"]
    );
    for (from, to) in [
        ("main#fallback", "shapes#Square"),
        ("main#total/shape", "shapes#Square"),
        ("main#each/shape", "shapes#Square"),
        ("shapes#make", "shapes#Square"),
        ("shapes#registry/circle", "shapes#Circle"),
    ] {
        assert_eq!(engine.providers("hasType", from, to), ["lsp"]);
    }
    for class in ["shapes#Square", "shapes#Circle"] {
        assert_eq!(
            engine.providers("implements", class, "shapes#Shape"),
            ["lsp", "static"]
        );
    }
    Ok(())
}

/// Both analyses type the closure parameter through `Iterator::map`. The recorded Rust
/// server also types the parameter through `Option::map_or` and selects `Square`'s
/// `Default` implementation from the declared binding type. Type uses stay equal.
#[cfg(unix)]
#[tokio::test]
async fn rust_recorded_server_adds_facts_to_the_static_answer() -> TestResult {
    let engine_directory = tempfile::tempdir()?;
    let configuration = recorded_engine(engine_directory.path(), RUST_RECORDED, &["rust"])?;
    let static_facts = served_facts(RUST_FILES, None, RUST_OWNER).await?;
    let engine = served_facts(RUST_FILES, Some(configuration), RUST_OWNER).await?;
    let counts = assert_engine_rule(&static_facts, &engine, "lsp");
    assert_eq!(
        counts,
        [
            ("calls", 7, 9),
            ("references", 17, 19),
            ("hasType", 7, 7),
            ("extends", 0, 0),
            ("implements", 3, 3),
        ]
    );
    assert_more(&counts, &["calls", "references"]);
    let reads = static_facts.structural.get("reads").expect("static reads");
    for source in ["total", "Square/default"] {
        assert!(
            reads
                .iter()
                .any(|(from, to)| from == source && to == "Square"),
            "{source} reads the written Square token"
        );
    }
    for (from, to) in [("first", "Circle/area"), ("inferred", "Square/default")] {
        assert_eq!(engine.providers("calls", from, to), ["lsp"]);
        assert_eq!(engine.providers("references", from, to), ["lsp"]);
    }
    assert_eq!(
        engine.providers("calls", "each", "Circle/area"),
        ["lsp", "static"]
    );
    assert_eq!(
        engine.providers("references", "each", "Circle/area"),
        ["lsp"]
    );
    assert_eq!(
        engine.providers("calls", "total", "Square/area"),
        ["lsp", "static"],
        "a call both analyses establish names both"
    );
    for implementor in ["Square", "Circle"] {
        let pair = (implementor.to_owned(), implementor.to_owned());
        for facts in [&static_facts, &engine] {
            assert!(facts.edges["references"].contains_key(&pair));
            assert!(!facts.edges["hasType"].contains_key(&pair));
        }
        assert_eq!(
            engine.providers("implements", implementor, "Shape"),
            ["lsp", "static"],
            "the server names the implementing type of the impl header"
        );
    }
    Ok(())
}

/// Writes the recorded answers into `directory` and names them as the engine of each of
/// `languages`.
#[cfg(unix)]
fn recorded_engine(
    directory: &std::path::Path,
    script: &str,
    languages: &[&str],
) -> TestResult<String> {
    let path = directory.join("recorded.sh");
    std::fs::write(&path, fake_engine::reading_messages(script))?;
    let command = serde_json::to_string(&path)?;
    let mut configuration = String::new();
    for language in languages {
        writeln!(
            configuration,
            "[languages.{language}.lsp]\ncommand = [\"sh\", {command}]"
        )?;
    }
    Ok(configuration)
}

/// `ty server` adds the same calls of `area` the embedded engine adds, as `lsp` facts.
#[tokio::test]
async fn live_ty_server_adds_facts_to_the_static_answer() -> TestResult {
    if !live_engine_gate::engine_live() {
        return Ok(());
    }
    let static_facts = served_facts(PYTHON_FILES, None, PYTHON_OWNER).await?;
    let (_directory, client, server_task) =
        served_workspace(PYTHON_FILES, Some(PYTHON_LIVE.to_owned())).await?;
    let engine = live_facts(&client, PYTHON_OWNER).await?;
    client.cancel().await?;
    server_task.await?;
    let counts = assert_engine_rule(&static_facts, &engine, "lsp");
    assert_more(&counts, &["calls", "references"]);
    for (from, to) in [
        ("main#each", "shapes#Square/area"),
        ("main#chained", "shapes#Circle/area"),
    ] {
        assert_eq!(engine.providers("calls", from, to), ["lsp"]);
    }
    Ok(())
}

/// typescript-language-server adds the calls and inferred types the recording holds.
#[cfg(unix)]
#[tokio::test]
async fn live_typescript_language_server_adds_facts_to_the_static_answer() -> TestResult {
    if !live_engine_gate::engine_live() {
        return Ok(());
    }
    let mut files = typescript_install::typescript_package_files().to_vec();
    files.extend_from_slice(TYPESCRIPT_SOURCES);
    let static_facts = served_facts(
        &files,
        Some(TYPESCRIPT_LIVE_SOURCES.to_owned()),
        TYPESCRIPT_OWNER,
    )
    .await?;
    let configuration = format!(
        "{TYPESCRIPT_LIVE_SOURCES}\n[languages.typescript.lsp]\ncommand = [\"{}\", \"--stdio\"]\n\
         initialization_options = {{ tsserver = {{ useSyntaxServer = \"never\" }} }}\n",
        typescript_install::LANGUAGE_SERVER_PROGRAM
    );
    let (_directory, client, server_task) = workspace_client::served_prepared_workspace(
        &files,
        Some(configuration),
        typescript_install::install_typescript_engine,
    )
    .await?;
    let engine = live_facts(&client, TYPESCRIPT_OWNER).await?;
    client.cancel().await?;
    server_task.await?;
    let counts = assert_engine_rule(&static_facts, &engine, "lsp");
    assert_more(&counts, &["calls", "references", "hasType"]);
    assert_eq!(
        engine.providers("calls", "main#total", "shapes#Square/area"),
        ["lsp", "static"]
    );
    for (from, to) in [
        ("main#lookup", "shapes#Circle/area"),
        ("main#mapped", "shapes#Circle/area"),
    ] {
        assert_eq!(engine.providers("calls", from, to), ["lsp"]);
    }
    Ok(())
}

/// rust-analyzer adds the `Option::map_or` closure call and the selected `Default` call.
#[tokio::test]
async fn live_rust_analyzer_adds_facts_to_the_static_answer() -> TestResult {
    if !live_engine_gate::engine_live() {
        return Ok(());
    }
    let static_facts = served_facts(RUST_FILES, None, RUST_OWNER).await?;
    let (_directory, client, server_task) =
        served_workspace(RUST_FILES, Some(RUST_LIVE.to_owned())).await?;
    let engine = live_facts(&client, RUST_OWNER).await?;
    client.cancel().await?;
    server_task.await?;
    let counts = assert_engine_rule(&static_facts, &engine, "lsp");
    assert_more(&counts, &["calls", "references"]);
    assert_eq!(
        engine.providers("calls", "each", "Circle/area"),
        ["lsp", "static"]
    );
    for (from, to) in [("first", "Circle/area"), ("inferred", "Square/default")] {
        assert_eq!(engine.providers("calls", from, to), ["lsp"]);
    }
    Ok(())
}

/// An inferred receiver reaches its method through engine claims at the public flows tool.
#[cfg(unix)]
#[tokio::test]
async fn flows_follow_an_engine_only_call() -> TestResult {
    let mut files = TYPESCRIPT_SOURCES.to_vec();
    files.push(TYPESCRIPT_PACKAGE);
    let engine_directory = tempfile::tempdir()?;
    let configuration = recorded_engine(
        engine_directory.path(),
        TYPESCRIPT_RECORDED,
        &["typescript"],
    )?;
    let arguments = serde_json::json!({
        "from": "rift://symbol/typescript/src/main#total",
        "to": "rift://symbol/typescript/src/shapes#Square/area"
    });
    let (_directory, client, server_task) = served_workspace(&files, Some(configuration)).await?;
    let (answer, _) = workspace_client::populated_answer(&client, "flows", &arguments).await?;
    client.cancel().await?;
    server_task.await?;
    let flows = answer["flows"]
        .as_array()
        .ok_or_else(|| format!("engine-only flow: {answer:#}"))?;
    assert!(
        flows.iter().any(|flow| {
            let Some(steps) = flow["steps"].as_array() else {
                return false;
            };
            steps.len() == 2
                && steps[0]["symbol"] == arguments["from"]
                && steps[1]["symbol"] == arguments["to"]
        }),
        "{answer:#}"
    );
    Ok(())
}

const SYMBOL_SOURCES_TYPESCRIPT: &[(&str, &str)] = &[
    (
        "web/label.ts",
        include_str!("fixtures/symbols_sources/typescript/web/label.ts"),
    ),
    (
        "web/label.tsx",
        include_str!("fixtures/symbols_sources/typescript/web/label.tsx"),
    ),
];

const SYMBOL_SOURCES_OVERLOADS: &[(&str, &str)] = &[(
    "src/parser.ts",
    include_str!("fixtures/symbols_sources/overloads/parser.ts"),
)];

/// The compact text of the settled `tool` answer, as the model reads it.
async fn rendered_text(
    client: &Client,
    tool: &'static str,
    arguments: &Value,
) -> TestResult<String> {
    workspace_client::populated_answer(client, tool, arguments).await?;
    let result = client
        .call_tool(workspace_client::tool_request(tool, arguments))
        .await?;
    Ok(result
        .content
        .first()
        .and_then(rmcp::model::ContentBlock::as_text)
        .ok_or("the answer holds its compact text")?
        .text
        .clone())
}

/// The sources of the first symbol `symbols` answers for `symbol`, with edges and preview.
async fn symbol_sources(client: &Client, symbol: &str) -> TestResult<Vec<Value>> {
    let arguments = serde_json::json!({"symbol": symbol, "include": ["edges", "preview"]});
    let (answer, _) = workspace_client::populated_answer(client, "symbols", &arguments).await?;
    let entry = &answer["symbols"][0];
    assert_eq!(entry["symbol"], symbol, "{answer:#}");
    assert_eq!(
        (&entry["page"], &entry["pages"]),
        (&1.into(), &1.into()),
        "{answer:#}"
    );
    Ok(entry["sources"]
        .as_array()
        .ok_or_else(|| format!("sources: {answer:#}"))?
        .clone())
}

/// One name written as a type and a constant in `label.ts` and a constant in `label.tsx`
/// answers three sources under one symbol: each with its own source address, kind and
/// preview, the `tsx` one naming its dialect, and each with the module's `contains` edge in.
#[tokio::test]
async fn symbols_answer_one_name_as_type_and_constants_in_two_dialects() -> TestResult {
    let (_directory, client, server_task) =
        served_workspace(SYMBOL_SOURCES_TYPESCRIPT, None).await?;
    let symbol = "rift://symbol/typescript/web/label#Label";
    let sources = symbol_sources(&client, symbol).await?;
    let text = rendered_text(
        &client,
        "symbols",
        &serde_json::json!({"symbol": symbol, "include": ["edges", "preview"]}),
    )
    .await?;
    client.cancel().await?;
    server_task.await?;
    let shape = sources
        .iter()
        .map(|source| {
            (
                source["path"].as_str().unwrap_or_default(),
                source["line"].as_u64().unwrap_or_default(),
                source["kind"].as_str().unwrap_or_default(),
                source["dialect"].as_str(),
                source["preview"].as_str().unwrap_or_default(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        shape,
        [
            (
                "web/label.ts",
                1,
                "type_alias",
                None,
                "type Label = { text: string };"
            ),
            (
                "web/label.ts",
                3,
                "variable",
                None,
                "Label = (text: string) => ({ text })"
            ),
            (
                "web/label.tsx",
                1,
                "variable",
                Some("tsx"),
                "Label = () => <label />"
            ),
        ],
        "{sources:#?}"
    );
    let addresses = sources
        .iter()
        .map(|source| source["source"].as_str().unwrap_or_default())
        .collect::<BTreeSet<_>>();
    assert_eq!(addresses.len(), 3, "{sources:#?}");
    for source in &sources {
        let incoming = &source["edges"]["in"];
        assert_eq!(incoming["total"], 1, "{source:#}");
        assert_eq!(incoming["items"][0]["kind"], "contains", "{source:#}");
        assert_eq!(
            incoming["items"][0]["symbol"], "rift://symbol/typescript/web/label",
            "{source:#}"
        );
        assert_eq!(incoming["items"][0]["path"], source["path"], "{source:#}");
        assert_eq!(source["edges"]["out"]["total"], 0, "{source:#}");
    }
    let address = |index: usize| sources[index]["source"].as_str().unwrap_or_default();
    let block = |index: usize, module: &str, preview: &str| {
        format!(
            "  {} :\n    edges:\n      in 1/1:\n        contains | rift://symbol/typescript/web/label | {module}:1\n    preview:\n      {preview}\n",
            address(index)
        )
    };
    assert_eq!(
        text,
        format!(
            "{symbol}\ncontext: worktree=. (main worktree)\n\nsources (1/1):\n{}{}{}",
            block(0, "web/label.ts", "type Label = { text: string };"),
            block(1, "web/label.ts", "Label = (text: string) => ({ text })"),
            block(2, "web/label.tsx", "Label = () => <label />"),
        )
    );
    Ok(())
}

/// Overloads of one function answer one source each, and a call to it reaches the
/// implementation: the `edges` answer names that source as the `target` of the call, in the
/// JSON and in the rendered row, and each source address selects one source alone.
#[tokio::test]
async fn symbols_answer_overloads_as_separate_sources_with_edge_targets() -> TestResult {
    let (_directory, client, server_task) =
        served_workspace(SYMBOL_SOURCES_OVERLOADS, None).await?;
    let symbol = "rift://symbol/typescript/src/parser#parse";
    let sources = symbol_sources(&client, symbol).await?;
    let shape = sources
        .iter()
        .map(|source| {
            (
                source["line"].as_u64().unwrap_or_default(),
                source["kind"].as_str().unwrap_or_default(),
                source["preview"].as_str().unwrap_or_default(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        shape,
        [
            (5, "function", "function parse(text: string): number;"),
            (6, "function", "function parse(value: number): number;"),
            (
                7,
                "function",
                "function parse(input: string | number): number {\n  return helper(Number(input));\n}"
            ),
        ],
        "{sources:#?}"
    );
    let addresses = sources
        .iter()
        .map(|source| source["source"].as_str().unwrap_or_default())
        .collect::<BTreeSet<_>>();
    assert_eq!(addresses.len(), 3, "{sources:#?}");
    let edge_symbols = |source: &Value, direction: &str, kind: &str| {
        source["edges"][direction]["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|edge| edge["kind"] == kind)
            .map(|edge| edge["symbol"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
    };
    let run = "rift://symbol/typescript/src/parser#run".to_owned();
    let helper = "rift://symbol/typescript/src/parser#helper".to_owned();
    for declaration in &sources[..2] {
        assert!(
            edge_symbols(declaration, "in", "calls").is_empty(),
            "{sources:#?}"
        );
        assert!(
            edge_symbols(declaration, "out", "calls").is_empty(),
            "{sources:#?}"
        );
    }
    assert_eq!(
        edge_symbols(&sources[2], "in", "calls"),
        std::slice::from_ref(&run),
        "{sources:#?}"
    );
    assert_eq!(
        edge_symbols(&sources[2], "out", "calls"),
        [helper],
        "{sources:#?}"
    );
    let arguments = serde_json::json!({"symbol": run});
    let (answer, _) = workspace_client::populated_answer(&client, "edges", &arguments).await?;
    let text = rendered_text(&client, "edges", &arguments).await?;
    let calls = answer["symbols"][0]["edges"]["out"]["items"]
        .as_array()
        .ok_or_else(|| format!("edges: {answer:#}"))?
        .iter()
        .filter(|edge| edge["kind"] == "calls")
        .collect::<Vec<_>>();
    let [call] = calls.as_slice() else {
        return Err(format!("one calls row: {answer:#}").into());
    };
    assert_eq!(call["symbol"], symbol, "{answer:#}");
    assert_eq!(call["path"], "src/parser.ts", "{answer:#}");
    assert_eq!(call["line"], 7, "{answer:#}");
    assert_eq!(call["target"], sources[2]["source"], "{answer:#}");
    assert!(
        text.contains(&format!(
            "calls    | {symbol} | src/parser.ts:7 | at src/parser.ts:12, src/parser.ts:12 to src/parser.ts:7\n"
        )),
        "{text}"
    );
    let arguments = serde_json::json!({"symbol": symbol, "source": sources[1]["source"]});
    let (selected, _) = workspace_client::populated_answer(&client, "symbols", &arguments).await?;
    client.cancel().await?;
    server_task.await?;
    let chosen = selected["symbols"][0]["sources"]
        .as_array()
        .ok_or_else(|| format!("selected: {selected:#}"))?;
    assert_eq!(chosen.len(), 1, "{selected:#}");
    assert_eq!(chosen[0]["source"], sources[1]["source"], "{selected:#}");
    Ok(())
}

/// Static analysis sees both calls. No graph question that needs the configured
/// language server can give a complete answer when its first start fails.
pub(crate) async fn missing_server() -> TestResult<workspace_client::ServedWorkspace> {
    served_workspace(
        &[("index.ts", "export function main() { middle(); }\nfunction middle() { leaf('zebraquartz'); }\nfunction leaf(value: string) { return value; }\n")],
        Some("[languages.typescript.lsp]\ncommand = ['rift_absent_engine', 'private-argument']\nrestart.attempts = 0\n".to_owned()),
    ).await
}

pub(crate) async fn start_refusal(
    client: &Client,
    tool: &'static str,
    arguments: &Value,
) -> TestResult<String> {
    let request = workspace_client::tool_request(tool, arguments);
    let refused = workspace_client::failed_call(client.call_tool(request).await)?;
    assert_eq!(
        refused.code,
        rift_protocol::error::ErrorCode::CapabilityUnavailable
    );
    assert_eq!(
        refused.retry,
        rift_protocol::error::RetryDirective::OperatorAction
    );
    let cause = std::process::Command::new("rift_absent_engine")
        .output()
        .expect_err("the configured program is absent")
        .to_string();
    for detail in [
        "rift_absent_engine",
        cause.as_str(),
        "[languages.typescript.lsp]",
        "rift.toml",
        "correct the language server setting",
    ] {
        assert!(refused.message.contains(detail), "{tool}: {refused:?}");
    }
    assert!(!refused.text.contains("private-argument"), "{refused:?}");
    Ok(refused.message)
}

#[tokio::test]
async fn edges_keeps_the_start_failure_after_the_restart_budget_is_spent() -> TestResult {
    let (_directory, client, task) = missing_server().await?;
    let main = workspace_client::captured_seed(&client, "main", "index.ts").await?;
    let arguments = serde_json::json!({"symbol": main, "direction": "out"});
    let first = start_refusal(&client, "edges", &arguments).await?;
    assert_eq!(start_refusal(&client, "edges", &arguments).await?, first);
    client.cancel().await?;
    task.await?;
    Ok(())
}
