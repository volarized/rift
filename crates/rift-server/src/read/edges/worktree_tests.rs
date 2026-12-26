//! The edges of a linked worktree that changed nothing, beside those of an index that holds
//! every file of it.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use rift_core::{LanguageFileSelections, ProjectPath, SourceVisibility, TextFileInclusion};
use rift_history::fixture::{commit_settled, git, init, settle_worktree};
use rift_index::{
    ProviderClaims, WorkspaceBase, WorkspaceIndex, WorkspaceIndexLimits, WorkspaceIndexPreparation,
};
use rift_protocol::configuration::HistoryConfiguration;
use rift_protocol::dependencies::DependenciesConfiguration;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::mcp_edges::EdgesInclude;
use rift_protocol::read::TraversalDirection;
use rift_protocol::symbol_read::SymbolCandidatesParams;

use crate::read::ReadService;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Modules declared by a line of another file, by their own file and by no declaration.
const FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
    ),
    (
        "src/lib.rs",
        "pub mod area;\npub mod user;\npub use area::scale;\n",
    ),
    (
        "src/area.rs",
        "pub mod unit;\npub fn area() -> u32 {\n    scale()\n}\npub fn scale() -> u32 {\n    unit::UNIT\n}\n",
    ),
    ("src/area/unit.rs", "pub const UNIT: u32 = 2;\n"),
    (
        "src/user.rs",
        "use crate::area::area;\npub fn user() -> u32 {\n    area()\n}\n",
    ),
    (
        "web/shape.ts",
        "export function side(): number {\n  return 1;\n}\n",
    ),
    (
        "web/user.ts",
        "import { side } from './shape';\nexport function user(): number {\n  return side();\n}\n",
    ),
    ("tools/__init__.py", "from .shape import side\n"),
    ("tools/shape.py", "def side():\n    return 1\n"),
    (
        "tools/run.py",
        "from tools import side\n\n\ndef run():\n    return side()\n",
    ),
];

fn whole(root: &Path) -> TestResult<WorkspaceIndex> {
    Ok(WorkspaceIndex::build_with_languages(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        &LanguageFileSelections::default(),
    )?)
}

fn serve(index: WorkspaceIndex) -> ReadService {
    ReadService::from_prepared_index(
        index,
        None,
        Arc::default(),
        HistoryConfiguration::default(),
        DependenciesConfiguration::default(),
    )
}

/// Every address a file declares and every one a use names as its owner or its target.
fn addresses(index: &WorkspaceIndex) -> TestResult<BTreeSet<SymbolAddress>> {
    let mut addresses = BTreeSet::new();
    for file in index.files() {
        for position in 0..file.syntax().symbols().len() {
            addresses.extend(index.symbol_fqdn_at(file.path(), position)?);
        }
    }
    for used in index.static_uses() {
        addresses.extend(used.owner.cloned());
        if let rift_provider::NormalizedTarget::Symbol(target) = used.target {
            addresses.insert(target);
        }
    }
    Ok(addresses)
}

/// The edges `service` answers for each of `addresses`, or its refusal, in one direction.
fn edges(
    service: &ReadService,
    addresses: &BTreeSet<SymbolAddress>,
    direction: TraversalDirection,
) -> TestResult<Vec<String>> {
    let context = service.local_context()?;
    let mut rows = Vec::with_capacity(addresses.len());
    for address in addresses {
        let request: SymbolCandidatesParams =
            serde_json::from_value(serde_json::json!({"fqdn": address, "max_results": 1000}))?;
        let read = service.symbol_edges_in_context(
            &request,
            &[direction],
            EdgesInclude { providers: true },
            None,
            &context,
            &ProviderClaims::default(),
        );
        let row = match read {
            Ok(read) => serde_json::to_string(&read.candidates)?,
            Err(refusal) => refusal.to_string(),
        };
        rows.push(format!("{} {row}", address.as_str()));
    }
    Ok(rows)
}

#[test]
fn an_untouched_worktree_answers_the_edges_of_every_symbol_as_a_whole_index() -> TestResult {
    let main = tempfile::tempdir()?;
    let parent = tempfile::tempdir()?;
    let linked = parent.path().join("linked");
    init(main.path());
    for (path, text) in FILES {
        let path = main.path().join(path);
        std::fs::create_dir_all(path.parent().ok_or("the file has a folder")?)?;
        std::fs::write(path, text)?;
    }
    let paths = FILES.iter().map(|(path, _)| path);
    commit_settled(main.path(), "three languages", paths.clone());
    git(
        main.path(),
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().ok_or("worktree path is UTF-8")?,
            "HEAD",
        ],
    );
    settle_worktree(&linked, paths);
    let mut preparation = WorkspaceIndexPreparation::new(
        &linked,
        WorkspaceIndexLimits::default(),
        &TextFileInclusion::default(),
        &LanguageFileSelections::default(),
    )?;
    assert!(preparation.overlay_on(WorkspaceBase::new(None, Arc::new(whole(main.path())?))));
    let total = preparation.discover(&SourceVisibility::default(), &|| false)?;
    let layered = serve(preparation.advance_to(total, &|| false)?);
    assert!(
        layered
            .index
            .takes_from_base(&ProjectPath::new("src/lib.rs")?),
        "the worktree reads the file that declares the modules from main"
    );
    let whole = serve(whole(&linked)?);

    let addresses = addresses(&whole.index)?;
    let outgoing = edges(&whole, &addresses, TraversalDirection::Out)?;
    let module = "rift://symbol/rust/beacon/area";
    let held = outgoing
        .iter()
        .find(|row| row.starts_with(&format!("{module} ")))
        .ok_or("the module is a symbol")?;
    assert!(held.contains(&format!("{module}#scale")), "{held}");
    let incoming = edges(&whole, &addresses, TraversalDirection::In)?;
    for (direction, expected) in [
        (TraversalDirection::Out, outgoing),
        (TraversalDirection::In, incoming),
    ] {
        let read = edges(&layered, &addresses, direction)?;
        for (read, expected) in read.iter().zip(&expected) {
            assert_eq!(read, expected, "{direction:?}");
        }
    }
    Ok(())
}
