//! Reads of one symbol against a pass that binds every use of the workspace through every
//! declaration of it: the records, the coverage, and the page an edges read serves.

use super::*;
use rift_protocol::read::{Extensions, Language, SourceUnitSpan};

/// Every use of a workspace, bound through all members of one language.
struct Whole {
    members: OccurrenceMembers,
    uses: Vec<Use>,
}

impl Whole {
    fn new(
        index: &crate::WorkspaceIndex,
        language: &Language,
        context: &LocalContext,
        claims: &crate::ProviderClaims,
    ) -> Self {
        let syntax = syntax();
        let members = index.record_members(language, context).expect("members");
        let mut uses = Vec::new();
        let mut repeats = BTreeMap::new();
        for row in index.static_uses() {
            let mut found = members
                .static_use(&row, context, index)
                .expect("static use");
            number_use(&mut found, row.kind, &mut repeats);
            uses.push(found);
        }
        for edge in index.occurrence_edges() {
            uses.extend(
                members
                    .edge_use(edge, &syntax, context, index)
                    .expect("edge use"),
            );
        }
        for row in &claims.rows {
            uses.extend(members.claim_use(row, context).expect("claim"));
        }
        Self { members, uses }
    }

    fn publication(
        &self,
        index: &crate::WorkspaceIndex,
        context: &LocalContext,
        (request, directions): (&SymbolCandidatesParams, &[TraversalDirection]),
        claims: &crate::ProviderClaims,
    ) -> Result<OccurrencePublication, SymbolUnavailableReason> {
        let provider = index.own_graph().publications().provider(&syntax());
        let mut publication = Publication {
            selected: index
                .selected_members(context, request)?
                .iter()
                .map(membership)
                .collect(),
            outgoing: directions.contains(&TraversalDirection::Out),
            incoming: directions.contains(&TraversalDirection::In),
            revision: provider.expect("syntax publication").revision().get(),
            records: Vec::new(),
            reached: BTreeMap::new(),
            contested: None,
            complete: calls_complete(index)?,
        };
        for found in &self.uses {
            publication.add(&self.members, found)?;
        }
        if !publication.reached.is_empty() {
            publication.contested = Some(std::mem::take(&mut publication.reached));
            for found in &self.uses {
                publication.add(&self.members, found)?;
            }
        }
        let mut coverage = claims.coverage.clone();
        coverage.insert(EdgeProvider::Static, publication.complete);
        OccurrencePublication::new(
            publication.records,
            coverage,
            context.clone(),
            index.occurrence_evidence()?,
        )
    }
}

fn syntax() -> ProviderId {
    ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID).expect("provider")
}

pub(super) fn context() -> LocalContext {
    LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=local&worktree=local&path=use.mjs",
        )
        .expect("source"),
        rift_protocol::context::ResolverInputs::new(Vec::new()).expect("inputs"),
    )
    .expect("context")
}

fn request(symbol: &SymbolAddress) -> SymbolCandidatesParams {
    serde_json::from_value(serde_json::json!({ "fqdn": symbol })).expect("request")
}

/// The records in a form that ignores their order and keeps every repeat.
fn encoded<'a>(records: impl IntoIterator<Item = &'a StoredOccurrence>) -> Vec<String> {
    let mut rows = records
        .into_iter()
        .map(|record| serde_json::to_string(record).expect("record"))
        .collect::<Vec<_>>();
    rows.sort();
    rows
}

/// Every address a record declares or a use names, in every layer of `index`.
fn addresses(index: &crate::WorkspaceIndex) -> BTreeSet<SymbolAddress> {
    let mut addresses = BTreeSet::new();
    let mut layer = Some(index);
    while let Some(index) = layer {
        let records = index.own_graph().records().iter();
        addresses.extend(records.filter_map(|record| record.identity().cloned()));
        layer = index.base().map(|base| base.index().as_ref());
    }
    for row in index.static_uses() {
        addresses.extend(row.owner.cloned());
        if let NormalizedTarget::Symbol(target) = row.target {
            addresses.insert(target);
        }
    }
    addresses
}

/// About how many claims one fixture gets: each read binds all of them.
const CLAIMS_MAX: usize = 40;

/// Engine claims beside the static uses: some repeat a use, some give it another target or
/// owner, and some lie where no use is. One use in `step` gets a claim.
fn claims(
    index: &crate::WorkspaceIndex,
    context: &LocalContext,
    step: usize,
) -> crate::ProviderClaims {
    let named = addresses(index).into_iter().collect::<Vec<_>>();
    let span = |binding: &DeclarationBinding, moved: bool| {
        let unit = SourceAddress::local_file(binding.unit().key().as_str()).expect("file");
        SourceUnitSpan {
            unit: context.qualify_source(&unit).expect("local file"),
            range: if moved {
                TextRange { start: 0, end: 1 }
            } else {
                TextRange {
                    start: binding.range().start(),
                    end: binding.range().end(),
                }
            },
        }
    };
    let mut rows = Vec::new();
    for (position, row) in index.static_uses().step_by(step).enumerate() {
        let NormalizedTarget::Symbol(target) = &row.target else {
            continue;
        };
        let other = |step: usize| named[position * step % named.len()].clone();
        let same_target = !position.is_multiple_of(3);
        rows.push(StoredEdge {
            from: row.owner.cloned().unwrap_or_else(|| other(5)),
            kind: ExactKind(row.kind.as_ref().to_owned()),
            kinds: vec![row.kind],
            to: if same_target {
                target.clone()
            } else {
                other(7)
            },
            occurrence: Some(span(row.source, position.is_multiple_of(5))),
            target_source: row
                .target_source
                .filter(|source| {
                    same_target && position.is_multiple_of(2) && rift_analysis::in_project(source)
                })
                .map(|source| span(source, false)),
            target_revision: None,
            provider: EdgeProvider::Engine,
            derivation: EdgeDerivation::Resolution,
            confidence: None,
            producer: None,
            extensions: Extensions::default(),
        });
    }
    assert!(!rows.is_empty(), "the fixture states claims");
    crate::ProviderClaims {
        refusals: BTreeSet::new(),
        rows,
        coverage: BTreeMap::from([(EdgeProvider::Engine, true)]),
        declared: Vec::new(),
    }
}

/// The page an edges read cuts from `publication`: its records in order, totals and coverage.
fn page(
    index: &crate::WorkspaceIndex,
    context: &LocalContext,
    publication: &OccurrencePublication,
    symbol: &SymbolCandidatesParams,
    direction: TraversalDirection,
) -> String {
    let read = index.occurrence_read(
        publication,
        context,
        &rift_provider::OccurrenceSelection {
            symbol: symbol.clone(),
            direction,
            providers: BTreeSet::new(),
            kinds: BTreeSet::new(),
        },
    );
    format!("{:?}", read.expect("occurrence read"))
}

/// The directions an edges read can ask for.
static DIRECTIONS: [&[TraversalDirection]; 3] = [
    &[TraversalDirection::In],
    &[TraversalDirection::Out],
    &[TraversalDirection::In, TraversalDirection::Out],
];

/// Asserts that every symbol of `index`, whole and by each of its sources, with and without
/// engine claims, reads what the whole pass gives. Each read is made in each of
/// [`DIRECTIONS`], or in one of them: with a `turn`, the reads of a pass take them in turn,
/// and the pass with claims starts one further. Returns how many records the reads held.
fn assert_reads(index: &crate::WorkspaceIndex, turn: Option<usize>) -> usize {
    let context = context();
    let mut held = 0;
    let uses = index.static_uses().count();
    let step = if turn.is_some() {
        uses.div_ceil(CLAIMS_MAX)
    } else {
        uses / CLAIMS_MAX
    };
    let engine = claims(index, &context, step.max(1));
    let passes = [&crate::ProviderClaims::default(), &engine];
    for (pass, claims) in passes.into_iter().enumerate() {
        let mut languages = BTreeMap::new();
        for (position, symbol) in addresses(index).into_iter().enumerate() {
            let language = symbol.language();
            if !produces_calls(&language) {
                continue;
            }
            let whole = languages
                .entry(language.name.clone())
                .or_insert_with(|| Whole::new(index, &language, &context, claims));
            let every = request(&symbol);
            let sources = index
                .selected_members(&context, &every)
                .expect("candidates")
                .iter()
                .map(|member| member.source().uri.clone())
                .collect::<BTreeSet<_>>();
            let one = sources.into_iter().map(|source| SymbolCandidatesParams {
                source: Some(source),
                ..every.clone()
            });
            for (read, asked) in std::iter::once(every.clone()).chain(one).enumerate() {
                let directions = turn.map_or(&DIRECTIONS[..], |turn| {
                    let taken = (turn + pass + position + read) % DIRECTIONS.len();
                    &DIRECTIONS[taken..=taken]
                });
                held += assert_read(index, &context, whole, (&asked, directions), claims);
            }
        }
    }
    held
}

fn assert_read(
    index: &crate::WorkspaceIndex,
    context: &LocalContext,
    whole: &Whole,
    (asked, directions): (&SymbolCandidatesParams, &[&[TraversalDirection]]),
    claims: &crate::ProviderClaims,
) -> usize {
    let mut held = 0;
    for &directions in directions {
        let place = format!("{} {:?} {directions:?}", asked.fqdn, asked.source);
        let expected = whole
            .publication(index, context, (asked, directions), claims)
            .expect("whole pass");
        let read = index
            .occurrence_publication(context, asked, directions, claims)
            .expect("publication");
        assert_eq!(
            encoded(read.records()),
            encoded(expected.records()),
            "{place}"
        );
        for direction in directions {
            assert_eq!(
                page(index, context, &read, asked, *direction),
                page(index, context, &expected, asked, *direction),
                "{place}"
            );
        }
        held += read.records().len();
    }
    held
}

/// Asserts that the uses of `target`, when no candidate declares it, are those `whole`, the pass
/// over every use, holds. A call stands twice in a publication, at the call and at its callee.
fn assert_undeclared(
    index: &crate::WorkspaceIndex,
    whole: &[StoredOccurrence],
    target: &SymbolAddress,
) -> bool {
    let claims = crate::ProviderClaims::default();
    let asked = request(target);
    let read = index
        .undeclared_publication(&context(), &asked, &[], &claims, &|| false)
        .expect("uses of an undeclared address");
    let Some(read) = read else {
        return false;
    };
    let uses = |records: &[StoredOccurrence]| {
        records
            .iter()
            .filter(|record| &record.target.candidate.owner == target)
            .map(|record| format!("{:?}", (&record.key, &record.owner, &record.kind)))
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(uses(read.records()), uses(whole), "{target}");
    !read.records().is_empty()
}

/// Asserts that the records and the owner looked up by target are those of the whole pass.
/// Returns how many targets a package or runtime owns.
fn assert_targets(index: &crate::WorkspaceIndex) -> usize {
    let context = context();
    let whole = index.occurrence_records(&context).expect("records");
    let owners = index.external_target_owners();
    let mut undeclared = 0;
    for target in addresses(index) {
        undeclared += usize::from(assert_undeclared(index, &whole, &target));
        let read = index
            .target_records(&context, std::slice::from_ref(&target))
            .expect("target records");
        let named = whole.iter().filter(|row| row.target.symbol == target);
        assert_eq!(encoded(&read), encoded(named), "{target}");
        assert_eq!(
            index.external_target_owner(&target),
            owners.get(&target).copied(),
            "{target}"
        );
    }
    assert_adjacent(index, &whole);
    assert!(
        undeclared > 0 || owners.is_empty(),
        "a library symbol has uses"
    );
    owners.len()
}

/// Asserts that the records read at an address, in both directions, and those read from one
/// file are the ones `whole`, the pass over every use, holds there.
fn assert_adjacent(index: &crate::WorkspaceIndex, whole: &[StoredOccurrence]) {
    let context = context();
    let named = addresses(index).into_iter().collect::<Vec<_>>();
    for direction in [TraversalDirection::Out, TraversalDirection::In] {
        let near = |record: &StoredOccurrence| match direction {
            TraversalDirection::Out => {
                let owner = record.owner.as_ref();
                owner.map(|owner| owner.candidate.owner.clone())
            }
            TraversalDirection::In => Some(record.target.candidate.owner.clone()),
        };
        for address in &named {
            let read = index
                .adjacent_records(&context, std::slice::from_ref(address), direction)
                .expect("records at an address");
            let expected = whole
                .iter()
                .filter(|record| near(record).as_ref() == Some(address));
            assert_eq!(encoded(&read), encoded(expected), "{address} {direction:?}");
        }
        let read = index
            .adjacent_records(&context, &named, direction)
            .expect("records at every address");
        let expected = whole
            .iter()
            .filter(|record| near(record).is_some_and(|address| named.contains(&address)));
        assert_eq!(encoded(&read), encoded(expected), "{direction:?}");
    }
    let units = index
        .static_uses()
        .map(|row| row.source.unit().clone())
        .collect::<BTreeSet<_>>();
    for unit in units {
        let read = index.unit_records(&context, &unit).expect("file records");
        let path = SourceTarget::Path(unit.key().as_str().to_owned());
        let expected = whole
            .iter()
            .filter(|record| record.source.target() == &path)
            .collect::<Vec<_>>();
        assert_eq!(encoded(&read), encoded(expected.iter().copied()), "{unit}");
        // The first module that owns a use of the file names the module of its other uses.
        let module = |record: &&StoredOccurrence| {
            let owner = record.owner.as_ref()?.candidate.owner.clone();
            owner.path().declarations().is_empty().then_some(owner)
        };
        assert_eq!(
            read.iter().find_map(|record| module(&record)),
            expected.iter().find_map(module),
            "{unit}"
        );
    }
}

/// Asserts that a walk reads at every visit of `index`, in both directions, the claims that a
/// pass over every use holds there. Returns how many claims the visits held.
fn assert_flow_claims(index: &crate::WorkspaceIndex) -> usize {
    use rift_provider::traversal::FlowEvidence as _;

    let context = context();
    let whole = index.occurrence_records(&context).expect("records");
    // The pass leaves out a use that no declaration owns and that reaches none.
    let binds =
        |record: &&StoredOccurrence| record.owner.is_some() || record.target.source.is_some();
    let mut evidence = OccurrenceFlowEvidence::new(index, &context).expect("flow evidence");
    let mut held = 0;
    for address in addresses(index) {
        if !produces_calls(&address.language()) {
            continue;
        }
        for visit in evidence.fqdn_visits(&address).expect("visits") {
            let place = format!("{address} {:?}", visit.source);
            let owned = whole.iter().filter(|record| {
                record.owner.as_ref().is_some_and(|owner| {
                    owner.candidate == visit.candidate
                        && Some(&owner.source) == visit.source.as_ref()
                })
            });
            let read = evidence
                .claims(&visit, TraversalDirection::Out)
                .expect("owned claims");
            assert_eq!(encoded(&read.records), encoded(owned), "{place}");
            let entering = whole
                .iter()
                .filter(|record| {
                    record.target.candidate == visit.candidate
                        && record.target.source == visit.source
                })
                .map(|record| (record.source.without_range(), &record.key))
                .collect::<Vec<_>>();
            let beside = whole
                .iter()
                .filter(|record| entering.contains(&(record.source.without_range(), &record.key)));
            let read = evidence
                .claims(&visit, TraversalDirection::In)
                .expect("entering claims");
            assert_eq!(
                encoded(read.records.iter().filter(binds)),
                encoded(beside),
                "{place}"
            );
            held += read.records.len();
        }
    }
    held
}

pub(super) fn indexed(files: &[(&str, &str)]) -> (crate::WorkspaceIndex, tempfile::TempDir) {
    let root = tempfile::tempdir().expect("workspace");
    for (path, body) in files {
        let file = root.path().join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("directory");
        std::fs::write(file, body).expect("source");
    }
    let index = crate::WorkspaceIndex::build(
        root.path(),
        crate::WorkspaceIndexLimits::default(),
        &rift_core::SourceVisibility::default(),
        &rift_core::TextFileInclusion::default(),
    )
    .expect("index");
    (index, root)
}

/// Local bindings, merged declarations, overloads, heritage, types, re-exports, library
/// targets, uses at file level, and `JavaScript` that uses `TypeScript`.
const ECMASCRIPT: &[(&str, &str)] = &[
    (
        "shapes.ts",
        "export interface Shape { area(): number; }\nexport interface Shape { name: string; }\nexport function make(kind: string): Shape;\nexport function make(kind: number): Shape;\nexport function make(kind: unknown): Shape { const local = () => new Circle(); function inner() { return local(); } return inner(); }\nexport namespace make { export const count = 1; }\nexport class Circle implements Shape { name = 'c'; area(): number { return size(this); } }\nexport class Ring extends Circle { inner: Circle = new Circle(); }\nexport type Any = Shape | Circle;\nfunction size(shape: Shape): number { return shape.area(); }\n",
    ),
    ("bare.ts", "// Declares and uses nothing.\n"),
    (
        "bare_user.ts",
        "import * as bare from './bare';\nexport const held = bare;\n",
    ),
    (
        "index.ts",
        "export { make as build, Circle } from './shapes';\nexport * from './shapes';\nexport * as shapes from './shapes';\nimport { build } from './index';\nexport const made = build('x');\n",
    ),
    (
        "use.mjs",
        "import { readFileSync } from 'node:fs';\nimport * as shapes from './shapes.ts';\nimport { build } from './index.ts';\nimport { twin } from './twin.mjs';\nexport function user() { readFileSync('a'); return build(build('b')); }\nshapes.make('c');\nuser();\ntwin();\n",
    ),
    (
        "twin.mjs",
        "import { user } from './use.mjs';\nexport function twin() { function helper() { return user(); } return helper(); }\n",
    ),
    (
        "twin.cjs",
        "const fs = require('node:fs');\nconst { missing } = require('absent');\nfunction twin() { missing(); return fs.readFileSync('t'); }\nmodule.exports = { twin };\ntwin();\n",
    ),
];

/// A module, a trait with its implementations, one source two modules hold, macros and the
/// standard library.
const RUST: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    ),
    (
        "src/lib.rs",
        "pub mod area;\n#[path = \"shared.rs\"]\npub mod left;\n#[path = \"shared.rs\"]\npub mod right;\npub use area::Area as Measured;\npub fn both() -> u8 { left::shared() + right::shared() }\n",
    ),
    (
        "src/area.rs",
        "use std::collections::BTreeMap;\npub trait Area { fn area(&self) -> u8; fn twice(&self) -> u8 { self.area() + self.area() } }\npub struct Square { pub side: u8 }\nimpl Area for Square { fn area(&self) -> u8 { fn inner(side: u8) -> u8 { side } inner(self.side) } }\nimpl Square { pub fn new() -> Self { Square { side: 1 } } }\npub fn held() -> BTreeMap<u8, Square> { let mut map = BTreeMap::new(); map.insert(1, Square::new()); map }\n",
    ),
    (
        "src/shared.rs",
        "pub fn shared() -> u8 { nested::leaf() }\nmod nested { pub fn leaf() -> u8 { crate::area::Square::new().side } }\n",
    ),
];

const PYTHON: &[(&str, &str)] = &[
    (
        "pack/__init__.py",
        "from .base import Base\nfrom .base import make as build\n",
    ),
    (
        "pack/base.py",
        "import os\nfrom typing import List\n\nclass Base:\n    def run(self) -> int:\n        return helper(os.getcwd())\n\ndef helper(value):\n    def inner():\n        return value\n    return inner()\n\ndef make() -> Base:\n    return Base()\n",
    ),
    (
        "pack/child.py",
        "from . import build\nfrom .base import Base\n\nclass Child(Base):\n    def run(self) -> int:\n        return super().run()\n\nbuild().run()\nChild().run()\n",
    ),
];

/// A module that re-exports a name, a file that imports it there, and a third file that
/// declares more of the module, and with it the module.
const AUGMENTED: &[(&str, &str)] = &[
    (
        "package.json",
        "{ \"name\": \"room\", \"version\": \"1.0.0\", \"type\": \"module\" }\n",
    ),
    ("src/a.ts", "export function make(): number { return 1; }\n"),
    ("src/index.ts", "export { make } from './a';\n"),
    (
        "src/use.ts",
        "import { make } from './index';\nexport function read(): number { return make(); }\n",
    ),
    (
        "src/adds.ts",
        "declare module './index' { export interface Claimed { fifth: number; } }\nexport {};\n",
    ),
];

/// Compares every read of `files`, and returns how many targets lie outside them.
fn assert_whole(files: &[(&str, &str)]) -> usize {
    let (index, _root) = indexed(files);
    assert!(assert_reads(&index, None) > 0);
    assert!(assert_flow_claims(&index) > 0);
    assert_targets(&index)
}

#[test]
fn ecmascript_reads_hold_what_a_pass_over_every_use_gives() {
    assert!(assert_whole(ECMASCRIPT) > 0, "`node:fs` is outside");
}

/// The declaration is the module's sole target candidate. Its file-local owner adds no
/// second record for a use of the module.
#[test]
fn a_module_another_file_declares_is_one_candidate_of_its_uses() {
    let (index, _root) = indexed(AUGMENTED);
    let context = context();
    let module = SymbolAddress::parse("rift://symbol/typescript/src/index").expect("module");
    for language in index.captured_languages().into_values() {
        let members = index.record_members(&language, &context).expect("members");
        assert_eq!(members.owned_by(&module).len(), 1);
        assert!(members.shared().is_empty());
    }
    let records = index.occurrence_records(&context).expect("records");
    let imports = records
        .iter()
        .filter(|record| {
            record.target.symbol == module && record.kinds.contains(&EdgeKind::Imports)
        })
        .count();
    assert_eq!(imports, 1, "the import of `src/use.ts`");
    assert!(assert_reads(&index, None) > 0);
    assert_targets(&index);
}

#[test]
fn rust_reads_hold_what_a_pass_over_every_use_gives() {
    assert_whole(RUST);
}

#[test]
fn python_reads_hold_what_a_pass_over_every_use_gives() {
    assert_whole(PYTHON);
}

#[test]
fn worktree_reads_hold_what_a_pass_over_every_use_gives() {
    const CHANGED: &[(&str, &str)] = &[
        // Changed: the declaration moves, and a use of it is new.
        (
            "shapes.ts",
            "export interface Shape { area(): number; }\nexport class Circle implements Shape { area(): number { return 2; } }\nexport function make(kind: string): Shape { return new Circle(); }\nexport const again = make('again');\n",
        ),
        // Renamed from `twin.mjs`.
        (
            "moved.mjs",
            "import { user } from './use.mjs';\nexport function twin() { function helper() { return user(); } return helper(); }\n",
        ),
        // Added.
        (
            "added.mjs",
            "import { make } from './shapes.ts';\nimport { f0 } from './apart/f0.mjs';\nmake('added');\nf0();\n",
        ),
        ("src/shared.rs", "pub fn shared() -> u8 { 3 }\n"),
    ];
    // Files that name nothing of the fixture: the edits invalidate less than half of the tree.
    // Two of them declare a function; the others only count.
    let apart = (0..14)
        .map(|i| {
            if i < 2 {
                (
                    format!("apart/f{i}.mjs"),
                    format!("export function f{i}() {{}}\nf{i}();\n"),
                )
            } else {
                (format!("apart/f{i}.toml"), "# Holds nothing.\n".to_owned())
            }
        })
        .collect::<Vec<_>>();
    let mut main = [ECMASCRIPT, RUST].concat();
    main.extend(
        apart
            .iter()
            .map(|(path, body)| (path.as_str(), body.as_str())),
    );
    let over = || {
        let (base, main) = indexed(&main);
        let (delta, worktree) = indexed(CHANGED);
        let removed = ["twin.mjs", "twin.cjs"]
            .map(|path| rift_core::ProjectPath::new(path).expect("path"))
            .into();
        let base = crate::WorkspaceBase::new(Some(7), std::sync::Arc::new(base));
        (delta.over(base, removed), [main, worktree])
    };
    // The two passes over each index start at other turns, so together the four make reads in
    // every direction. The tests of one tree above make each read in each direction.
    let (unresolved, _roots) = over();
    assert!(unresolved.resolved_edges().is_none());
    assert!(assert_reads(&unresolved, Some(0)) > 0);

    let (index, _roots) = over();
    let index = index.resolve_edges().expect("resolved edges");
    assert!(index.base().is_some() && index.resolved_edges().is_some());
    assert!(assert_reads(&index, Some(2)) > 0);
    assert!(assert_flow_claims(&index) > 0);
    assert!(assert_targets(&index) > 0);
}

/// The package `test` and the runtime module `node:test` give one address two owners. Which
/// one a read names does not depend on the file edited last, in the main checkout and in a
/// worktree: it is the one an index from nothing names.
#[test]
fn an_edit_keeps_the_owner_of_an_address_two_owners_share() {
    const RUNTIME: (&str, &str) = (
        "a.mjs",
        "import { describe } from 'node:test';\ndescribe('runtime');\n",
    );
    const PACKAGE: (&str, &str) = (
        "b.mjs",
        "import { describe } from 'test';\ndescribe('package');\n",
    );
    let apart = (0..14)
        .map(|i| {
            (
                format!("apart/f{i}.mjs"),
                format!("export function f{i}() {{}}\n"),
            )
        })
        .collect::<Vec<_>>();
    let mut files = vec![
        (
            "package.json",
            "{ \"name\": \"app\", \"dependencies\": { \"test\": \"^3.3.0\" } }\n",
        ),
        RUNTIME,
        PACKAGE,
    ];
    files.extend(
        apart
            .iter()
            .map(|(path, body)| (path.as_str(), body.as_str())),
    );
    let (whole, _root) = indexed(&files);
    let shared = whole
        .static_uses()
        .filter_map(|row| match row.target {
            NormalizedTarget::Symbol(target) => Some((target, row.target_owner?.clone())),
            NormalizedTarget::Contribution(_) => None,
        })
        .filter(|(target, _)| target.as_str() == "rift://symbol/javascript/test#describe")
        .collect::<BTreeSet<_>>();
    assert_eq!(shared.len(), 2, "{shared:?}");
    assert!(assert_targets(&whole) > 0);

    for (path, body) in [RUNTIME, PACKAGE] {
        let edited = format!("{body}describe('edited');\n");
        let mut tree = files.clone();
        for file in &mut tree {
            if file.0 == path {
                file.1 = edited.as_str();
            }
        }
        let (cold, _cold_root) = indexed(&tree);
        let expected = cold.external_target_owners();

        let (main, root) = indexed(&files);
        std::fs::write(root.path().join(path), &edited).expect("edited source");
        let changes = crate::capture_changes(
            root.path(),
            crate::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &main,
        )
        .expect("capture")
        .into_changes();
        let next = main.rebuilt(&changes).expect("the rebuild must land");
        assert_eq!(next.external_target_owners(), expected, "main, {path}");
        assert_targets(&next);

        let (delta, _worktree) = indexed(&[(path, edited.as_str())]);
        let base = crate::WorkspaceBase::new(Some(7), std::sync::Arc::new(main));
        let over = delta
            .over(base, BTreeSet::new())
            .resolve_edges()
            .expect("resolved edges");
        assert!(over.base().is_some() && over.resolved_edges().is_some());
        assert_eq!(over.external_target_owners(), expected, "worktree, {path}");
        assert_targets(&over);
    }
}

#[test]
fn shared_external_calls_have_one_record_per_placement() {
    let (index, _root) = indexed(&[
        RUST[0],
        (
            "src/lib.rs",
            "#[path = \"../tests/support.rs\"] mod helpers;",
        ),
        ("tests/one.rs", "mod support;"),
        ("tests/two.rs", "mod support;"),
        (
            "tests/support.rs",
            "pub fn run() { let _ = Vec::<u8>::new(); }",
        ),
    ]);
    let records = index.occurrence_records(&context()).expect("records");
    let mut owners = records
        .iter()
        .filter(|row| row.kinds.contains(&EdgeKind::Calls))
        .filter_map(|row| Some(row.owner.as_ref()?.candidate.owner.as_str()))
        .collect::<Vec<_>>();
    owners.sort_unstable();
    assert_eq!(
        owners,
        [
            "rift://symbol/rust/one/support#run",
            "rift://symbol/rust/sample/helpers#run",
            "rift://symbol/rust/support#run",
            "rift://symbol/rust/two/support#run",
        ]
    );
}

fn assert_augmented_file_owner(index: &crate::WorkspaceIndex) {
    let context = context();
    let module = SymbolAddress::parse("rift://symbol/typescript/src/index").expect("module");
    let mut asked = request(&module);
    let candidates = index.selected_members(&context, &asked).expect("symbols");
    let file = candidates
        .iter()
        .find(|row| {
            matches!(row.source().uri.target(), rift_protocol::identity::SourceTarget::Path(path)
            if path == "src/index.ts")
        })
        .expect("symbol with its own file as source");
    asked.source = Some(file.source().uri.clone());
    assert_eq!(
        index
            .selected_members(&context, &asked)
            .expect("file symbols")
            .len(),
        1
    );
    let publication = index
        .occurrence_publication(
            &context,
            &asked,
            &[TraversalDirection::Out],
            &crate::ProviderClaims::default(),
        )
        .expect("file edges");
    assert!(
        !publication.records().is_empty(),
        "the file owns its re-export"
    );
    for record in publication.records() {
        let owner = record.owner.as_ref().expect("module owner");
        assert_eq!(owner.candidate.owner, module);
        assert_eq!(Some(&owner.source), asked.source.as_ref());
    }
    let all = index.occurrence_records(&context).expect("whole records");
    assert_eq!(
        all.iter()
            .filter(|row| row.target.symbol == module && row.kinds.contains(&EdgeKind::Imports))
            .count(),
        1
    );
    assert!(assert_reads(index, Some(0)) > 0);
}

#[test]
fn augmented_file_owns_its_uses_after_edits_and_in_a_worktree() {
    let (mut index, root) = indexed(AUGMENTED);
    assert_augmented_file_owner(&index);
    for body in ["export {};\n", AUGMENTED[4].1] {
        std::fs::write(root.path().join("src/adds.ts"), body).expect("augmentation edit");
        let changes = crate::capture_changes(
            root.path(),
            crate::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &index,
        )
        .expect("capture")
        .into_changes();
        index = index.rebuilt(&changes).expect("incremental index");
        assert_augmented_file_owner(&index);
        let mut files = AUGMENTED.to_vec();
        files[4].1 = body;
        let (cold, _cold_root) = indexed(&files);
        assert_augmented_file_owner(&cold);
        let (base, _base_root) = indexed(AUGMENTED);
        let (delta, _delta_root) = indexed(&[("src/adds.ts", body)]);
        let base = crate::WorkspaceBase::new(Some(7), std::sync::Arc::new(base));
        let over = delta
            .over(base, BTreeSet::new())
            .resolve_edges()
            .expect("worktree");
        assert_augmented_file_owner(&over);
    }
}

#[test]
fn python_engine_and_static_claims_compete_at_the_same_latin1_offset() {
    let root = tempfile::tempdir().expect("workspace");
    let bytes =
        b"# coding: latin-1\n# caf\xe9\ndef left(): pass\ndef right(): pass\ndef run(): left()\n";
    std::fs::write(root.path().join("sample.py"), bytes).expect("source");
    let index = crate::WorkspaceIndex::build(
        root.path(),
        crate::WorkspaceIndexLimits::default(),
        &rift_core::SourceVisibility::default(),
        &rift_core::TextFileInclusion::default(),
    )
    .expect("index");
    let context = context();
    let mut engine = claims(&index, &context, 1);
    let symbol = |name| {
        SymbolAddress::parse(&format!("rift://symbol/python/sample#{name}")).expect("symbol")
    };
    let left = symbol("left");
    let right = symbol("right");
    let start = bytes
        .windows(4)
        .rposition(|name| name == b"left")
        .expect("callee") as u64;
    let claim = engine.rows.first_mut().expect("claim");
    claim.from = symbol("run");
    claim.to = right.clone();
    claim.target_source = None;
    claim.occurrence.as_mut().expect("place").range = TextRange {
        start,
        end: start + 4,
    };
    engine.rows.truncate(1);
    let whole = Whole::new(&index, &right.language(), &context, &engine);
    let asked = request(&right);
    let directions = &[TraversalDirection::In];
    let read = index
        .occurrence_publication(&context, &asked, directions, &engine)
        .expect("claims");
    for target in [left, right] {
        assert!(read.records().iter().any(|row| row.target.symbol == target));
    }
    assert_read(&index, &context, &whole, (&asked, &[directions]), &engine);
}
