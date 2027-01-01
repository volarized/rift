//! JavaScript and TypeScript files with so many sites that several workers share them.

use super::rust_passes_ahead::with_workers;
use super::{
    ParsedSource, parse_sources, parse_sources_with_keys, resolution_from_parsed,
    resolution_with_contents, resolve_unshared, target,
};
use crate::WorkspaceSemantics;
use crate::static_resolution::{
    ExternalOccurrence, PIECE_SITES, StaticOccurrence, StaticReplay, StaticResolution,
    WHOLE_SITES_MAX, resolve_reusing,
};
use rift_core::{DeclarationBinding, ReferenceRole};
use rift_protocol::read::EdgeKind;

const METADATA: (&str, &str) = (
    "package.json",
    r#"{"name":"app","dependencies":{"zod":"^4"}}"#,
);

const TYPED_HEAD: &str = "\
import { z } from 'zod';
import type { ZodType as Schema } from 'zod';
import type { Absent } from 'undeclared';
import * as hub from './hub.js';
import { other } from './other.js';
import type { Kind } from './other.js';
const shared = other();
";
/// Shadowed names, members of `this` and `super`, types of a package, exports, parameters and
/// sites without an answer. `N` stands for the number of the block.
const TYPED_BLOCK: &str = "\
export interface ShapeN extends hub.Root { size: number; kind: Kind; }
type LateN = Absent | hub.Missing | ShapeN;
class BaseN {
  value: Kind;
  step(count: number): Kind { return this.value; }
  static make() { return new BaseN(); }
}
class DerivedN extends BaseN {
  step(count: number): Kind { this.value = shared; super.step(count); return this.value; }
}
let tallyN = 0;
function runN(input: Schema, late: LateN, shape: ShapeN): BaseN {
  const value = other();
  { const value = shape.size; hub.follow(value); }
  tallyN = tallyN + 1;
  z.string();
  missingN(value);
  const made = BaseN.make();
  made.step(value);
  [value].map((entry) => entry === value);
  return made;
}
export { runN as goN };
";
const TYPED_FILES: [(&str, &str); 2] = [
    (
        "hub.ts",
        "export * from './other.js';\nexport class Root {}\n\
         export function follow(value: number) { return value; }\n",
    ),
    (
        "other.ts",
        "export type Kind = number;\nexport function other(): Kind { return 1; }\n",
    ),
];

const WRITTEN_HEAD: &str = "\
import { z } from 'zod';
import * as hub from './hub.js';
import { other } from './other.js';
const shared = other();
";
const WRITTEN_BLOCK: &str = "\
/** @typedef {{ size: number }} ShapeN */
class BaseN extends hub.Root {
  step(count) { return this.value; }
  static make() { return new BaseN(); }
}
class DerivedN extends BaseN {
  constructor() { super(); this.value = shared; }
  step(count) { super.step(count); return this.value; }
}
let tallyN = 0;
/**
 * @param {import('zod').ZodType} input
 * @param {ShapeN} shape
 */
function runN(input, shape) {
  const value = other();
  { const value = shape.size; hub.follow(value); }
  tallyN = tallyN + 1;
  z.string();
  missingN(value);
  const made = BaseN.make();
  made.step(value);
  [value].map((entry) => entry === value);
  return made;
}
export { runN as goN };
";
const WRITTEN_FILES: [(&str, &str); 2] = [
    (
        "hub.js",
        "export * from './other.js';\nexport class Root {}\n\
         export function follow(value) { return value; }\n",
    ),
    ("other.js", "export function other() { return 1; }\n"),
];

/// A language, the path and the text of a file one worker resolves, and the files it imports.
type Fixture = (
    &'static str,
    &'static str,
    String,
    [(&'static str, &'static str); 2],
);

fn fixtures() -> [Fixture; 3] {
    let blocks = |head: &str, block: &str| {
        let blocks = (0..8).map(|number| block.replace('N', &number.to_string()));
        format!("{head}{}", blocks.collect::<String>())
    };
    let elements = format!(
        "{TYPED_BLOCK}const viewN = <Panel kind={{other()}}>{{shared}}</Panel>;\n\
         function Panel(props: {{ kind: Kind }}) {{ return props.kind; }}\n"
    )
    .replace("Panel", "PanelN");
    [
        (
            "typescript",
            "main.ts",
            blocks(TYPED_HEAD, TYPED_BLOCK),
            TYPED_FILES,
        ),
        (
            "typescript",
            "main.tsx",
            blocks(TYPED_HEAD, &elements),
            TYPED_FILES,
        ),
        (
            "javascript",
            "main.js",
            blocks(WRITTEN_HEAD, WRITTEN_BLOCK),
            WRITTEN_FILES,
        ),
    ]
}

/// `source` with a function behind it whose calls alone are more sites than one worker takes.
fn enlarged(source: &str) -> String {
    let calls = "filler(); ".repeat(WHOLE_SITES_MAX + 1);
    format!("{source}function filler() {{ {calls}}}\n")
}

/// How many names a file uses, and how many sites it has.
fn sites((_, syntax, _): &ParsedSource) -> (usize, usize) {
    let facts = syntax.static_facts().expect("static facts");
    let names = facts.references().len();
    (names, names + facts.calls().len() + syntax.symbols().len())
}

fn resolve_all(
    language: &str,
    sources: &[(&str, &str)],
    parsed: &[ParsedSource],
) -> StaticResolution {
    resolution_from_parsed(
        language,
        sources,
        &[METADATA],
        parsed,
        &|graph, documents, namespace| resolve_reusing(graph, documents, &[], namespace, None),
    )
}

/// The rows of the first `length` bytes of the file at `path` and of the other files, in their
/// order, and the counts of all sites without an answer.
fn stated<'result>(
    result: &'result StaticResolution,
    path: &str,
    length: usize,
) -> (
    Vec<&'result StaticOccurrence>,
    Vec<&'result ExternalOccurrence>,
    String,
) {
    let length = u64::try_from(length).expect("a length");
    let is_stated = |site: &DeclarationBinding| {
        site.unit().key().as_str() != path || site.range().start() < length
    };
    let rows = result.occurrences.iter();
    let external = result.external.iter();
    let unanswered = (&result.omitted, result.unresolved_sites, &result.edge_calls);
    (
        rows.filter(|row| is_stated(&row.binding)).collect(),
        external.filter(|row| is_stated(&row.binding)).collect(),
        format!("{unanswered:?}"),
    )
}

/// Whether the primary pass over the file at `path` asked the same in both, apart from what
/// the function behind the large one asks.
fn assert_asked_alike(small: &StaticReplay, large: &StaticReplay, path: &str) {
    let [small, large] = [small, large].map(|replay| {
        let questions = replay.primary_questions(path).into_iter();
        let questions = questions.map(|question| format!("{question:?}"));
        questions
            .filter(|question| !question.contains("filler"))
            .collect::<Vec<_>>()
    });
    assert!(!small.is_empty(), "{path}");
    assert_eq!(large, small, "{path}");
}

/// Each file is resolved once by one worker and once with a function behind it that makes it
/// large. Its other rows, their order, the counts and what the pass asked stay the same.
#[test]
fn a_large_ecmascript_file_states_what_one_worker_finds() {
    for (language, path, source, others) in fixtures() {
        let large = enlarged(&source);
        let [small, large] = [&source, &large].map(|text| {
            let mut sources = vec![(path, text.as_str())];
            sources.extend(others);
            sources
        });
        let keys = small.iter();
        let keys = keys
            .map(|(_, text)| crate::test_capture::static_key(text))
            .collect::<Vec<_>>();
        let whole = parse_sources_with_keys(&small, &keys);
        let shared = parse_sources_with_keys(&large, &keys);
        let (names, count) = sites(&whole[0]);
        assert!(names > 2 * PIECE_SITES, "{path}: {names} names");
        assert!(count <= WHOLE_SITES_MAX, "{path}: {count} sites");

        let result = resolve_all(language, &small, &whole);
        let expected = stated(&result, path, source.len());
        for role in [
            ReferenceRole::Call,
            ReferenceRole::Read,
            ReferenceRole::Write,
        ] {
            assert!(
                expected.0.iter().any(|row| row.role == role),
                "{path}: {role:?}"
            );
        }
        for kind in [EdgeKind::Contains, EdgeKind::Overrides] {
            assert!(
                expected.0.iter().any(|row| row.edge_kind == Some(kind)),
                "{path}: {kind:?}"
            );
        }
        if language == "typescript" {
            let is_type = |role| role == ReferenceRole::Type;
            assert!(expected.0.iter().any(|row| is_type(row.role)), "{path}");
            assert!(expected.1.iter().any(|row| is_type(row.role)), "{path}");
            assert!(result.omitted.contains_key(&EdgeKind::HasType), "{path}");
        }
        let asked = result.replay.as_deref().expect("a retained replay");

        let results = [1, 8].map(|workers| {
            let mut result = with_workers(workers, || resolve_all(language, &large, &shared));
            let found = stated(&result, path, source.len());
            assert_eq!(found, expected, "{path}, {workers} workers");
            let replay = result.replay.take().expect("a retained replay");
            assert_asked_alike(asked, &replay, path);
            format!("{result:?}")
        });
        assert_eq!(results[0], results[1], "{path}: 1 and 8 workers");
    }
}

/// A large file whose last call, read and type and whose last declaration alone lead to a file
/// of their own each, all through one module that exports them again. Nothing leads to
/// `apart.ts`.
fn followed() -> Vec<ParsedSource> {
    let functions = (0..=PIECE_SITES).map(|at| format!("function own{at}() {{}}\n"));
    let names = "{ let own: Own = seen; } ".repeat(PIECE_SITES + 1);
    let calls = "filler(); ".repeat(WHOLE_SITES_MAX);
    let many = format!(
        "import * as hub from './hub.js';\ninterface Own {{}}\nconst seen = {{}};\n\
         function filler() {{}}\n{}\
         export function many() {{ {names}{calls}\
         hub.called(); hub.value; let held: hub.Held; }}\n\
         class Last extends hub.Base {{ step() {{}} }}\n",
        functions.collect::<String>()
    );
    parse_sources(&[
        ("many.ts", many.as_str()),
        (
            "hub.ts",
            "export * from './called.js';\nexport * from './read.js';\n\
             export * from './named.js';\nexport * from './base.js';\n",
        ),
        (
            "base.ts",
            "import { Root } from './root.js';\nexport class Base extends Root {}\n",
        ),
        ("called.ts", "export function called() {}\n"),
        ("read.ts", "export const value = 1;\n"),
        ("named.ts", "export interface Held {}\n"),
        ("root.ts", "export class Root { step() {} }\n"),
        ("apart.ts", "export function alone() {}\n"),
    ])
}

/// A large JavaScript file in which a type in a comment alone leads to `types.mjs`. Nothing
/// leads to `apart.mjs`.
fn documented() -> Vec<ParsedSource> {
    let calls = "filler(); ".repeat(WHOLE_SITES_MAX + 1);
    let many = format!(
        "function filler() {{}}\nexport function many() {{ {calls}}}\n\
         /** @type {{import('./types.mjs').Thing}} */\nexport let value;\n"
    );
    parse_sources(&[
        ("many.mjs", many.as_str()),
        ("types.mjs", "export class Thing {}\n"),
        ("apart.mjs", "export function alone() {}\n"),
    ])
}

/// Resolves `parsed` as an update of the index after `previous` does.
fn publish(
    language: &str,
    parsed: &[ParsedSource],
    previous: Option<(&WorkspaceSemantics, &StaticReplay)>,
) -> (WorkspaceSemantics, StaticResolution) {
    let (earlier, previous) = previous.unzip();
    let sources = parsed.iter();
    let sources = sources
        .map(|(path, _, text)| (path.as_str(), text.as_str()))
        .collect::<Vec<_>>();
    resolution_with_contents(
        language,
        &sources,
        &[],
        parsed,
        &[],
        earlier,
        &|graph, documents, namespace| resolve_reusing(graph, documents, &[], namespace, previous),
    )
}

/// `parsed` resolved without an earlier publication.
fn resolve_apart(language: &str, parsed: &[ParsedSource]) -> StaticResolution {
    let sources = parsed.iter();
    let sources = sources
        .map(|(path, _, text)| (path.as_str(), text.as_str()))
        .collect::<Vec<_>>();
    resolution_from_parsed(language, &sources, &[], parsed, &resolve_unshared)
}

/// A file by its position, its text after the edit, and the row that leads there before.
type Edit = (usize, &'static str, fn(&StaticOccurrence) -> bool);

/// Whether `row` names the declaration `name` of the file at `path`.
fn names(row: &StaticOccurrence, path: &str, name: &str) -> bool {
    let declared = row.target_binding.as_ref();
    declared.is_some_and(|declared| declared.unit().key().as_str() == path)
        && target(row).ends_with(name)
}

/// Each of the `edits` runs the first file of `parsed` again, which is the large one. An edit
/// of the last file, which nothing names, does not.
fn assert_follows(language: &str, parsed: &[ParsedSource], edits: &[Edit]) {
    let large = parsed[0].0.as_str();
    let edited = |at: usize, text: &str| {
        let mut edited = parsed.to_vec();
        edited[at] = parse_sources(&[(parsed[at].0.as_str(), text)]).remove(0);
        edited
    };
    let before = resolve_apart(language, parsed);
    let mut updates = Vec::new();
    for &(at, text, is_row) in edits {
        let edited = edited(at, text);
        // Whether the large file states such a row.
        let states = |result: &StaticResolution| {
            let mut rows = result.occurrences.iter();
            rows.any(|row| row.binding.unit().key().as_str() == large && is_row(row))
        };
        assert!(states(&before), "{text}");
        assert!(!states(&resolve_apart(language, &edited)), "{text}");
        updates.push((text, edited, false));
    }
    let text = "export function other() {}\n";
    updates.push((text, edited(parsed.len() - 1, text), true));
    for workers in [1, 8] {
        with_workers(workers, || {
            let (graph, first) = publish(language, parsed, None);
            let held = first.replay.as_deref().expect("a retained replay");
            for (text, edited, stays) in &updates {
                let (_, mut next) = publish(language, edited, Some((&graph, held)));
                let replay = next.replay.take().expect("a retained replay");
                let is_held = replay.holds_same_primary(held, large);
                assert_eq!(is_held, *stays, "{text}");
                let apart = resolve_apart(language, edited);
                assert_eq!(format!("{next:?}"), format!("{apart:?}"), "{text}");
            }
        });
    }
}

/// What each worker reads joins one record: what one call, read or declaration alone leads to
/// runs the large file again. The enum pass looks up a qualified type once more after the
/// workers, so the type here follows by either record.
#[test]
fn a_large_ecmascript_file_follows_a_declaration_that_one_site_names() {
    let edits: [Edit; 4] = [
        (3, "export function walk() {}\n", |row| {
            row.role == ReferenceRole::Call && names(row, "called.ts", "called")
        }),
        (4, "export const other = 1;\n", |row| {
            row.role == ReferenceRole::Read && names(row, "read.ts", "value")
        }),
        (5, "export interface Kept {}\n", |row| {
            row.role == ReferenceRole::Type && names(row, "named.ts", "Held")
        }),
        (6, "export class Root { walk() {} }\n", |row| {
            row.edge_kind == Some(EdgeKind::Overrides) && names(row, "root.ts", "step")
        }),
    ];
    assert_follows("typescript", &followed(), &edits);
}

/// Only the workers look up a type in a comment, so what they read alone runs the file again.
#[test]
fn a_large_javascript_file_follows_a_type_that_one_comment_names() {
    let edits: [Edit; 1] = [(1, "export class Other {}\n", |row| {
        row.role == ReferenceRole::Type && names(row, "types.mjs", "Thing")
    })];
    assert_follows("javascript", &documented(), &edits);
}

/// Another class behind a `return` concerns the file that reads a member of the result. The
/// files that only call the function, or read another one of the module, keep their rows.
#[test]
fn an_edited_return_runs_only_the_readers_of_its_result_again() {
    const MADE: &str = "export class One { go() {} }\nexport class Two { go() {} }\n\
        export function make() { return new One(); }\n\
        export function other() { return new One(); }\n";
    for asynchronous in [false, true] {
        let made = if asynchronous {
            MADE.replace("function make", "async function make")
        } else {
            MADE.to_owned()
        };
        let reader = if asynchronous {
            "import { make } from './made'; export async function reads() { (await make()).go(); }"
        } else {
            "import { make } from './made'; export function reads() { make().go(); }"
        };
        let before = parse_sources(&[
            ("made.ts", made.as_str()),
            ("reads.ts", reader),
            (
                "calls.ts",
                "import { make } from './made';\nexport function calls() { make(); }\n",
            ),
            (
                "beside.ts",
                "import { other } from './made';\n\
                 export function beside() { other().go(); }\n",
            ),
        ]);
        let edited = made.replacen("new One()", "new Two()", 1);
        let mut after = before.clone();
        after[0] = parse_sources(&[("made.ts", edited.as_str())]).remove(0);
        let (graph, first) = publish("typescript", &before, None);
        let held = first.replay.as_deref().expect("a retained replay");
        let (_, mut next) = publish("typescript", &after, Some((&graph, held)));
        let replay = next.replay.take().expect("a retained replay");
        let kept = ["reads.ts", "calls.ts", "beside.ts"].map(|path| {
            assert!(held.holds_primary(path), "{path}");
            replay.holds_same_primary(held, path)
        });
        assert_eq!(kept, [false, true, true]);
        let apart = resolve_apart("typescript", &after);
        assert_eq!(format!("{next:?}"), format!("{apart:?}"));
    }
}

#[test]
fn a_promise_beside_an_async_function_runs_the_readers_of_its_result_again() {
    const OWNER: &str = "export class K { go() {} }
        export async function make() { return new K(); }
        export function apart() {}
";
    let gives_member = |result: &StaticResolution| {
        let mut rows = result.occurrences.iter();
        rows.any(|row| row.role == ReferenceRole::Call && names(row, "owner.ts", "go"))
    };
    for declared in [
        "interface Promise<T> {}
",
        "import { Promise } from './own';
",
    ] {
        let with = format!("{OWNER}{declared}");
        for (old, new) in [(OWNER, with.as_str()), (with.as_str(), OWNER)] {
            let before = parse_sources(&[
                ("owner.ts", old),
                (
                    "own.ts",
                    "export class Promise<T> {}
",
                ),
                (
                    "awaits.ts",
                    "import { make } from './owner';
                    export async function awaits() { (await make()).go(); }
",
                ),
                (
                    "calls.ts",
                    "import { apart } from './owner';
                    export function calls() { apart(); }
",
                ),
            ]);
            let mut after = before.clone();
            after[0] = parse_sources(&[("owner.ts", new)]).remove(0);
            let (graph, first) = publish("typescript", &before, None);
            assert_eq!(gives_member(&first), old == OWNER, "{old}");
            let held = first.replay.as_deref().expect("a retained replay");
            let (_, mut next) = publish("typescript", &after, Some((&graph, held)));
            let replay = next.replay.take().expect("a retained replay");
            assert_eq!(gives_member(&next), new == OWNER, "{old} to {new}");
            let kept = ["awaits.ts", "calls.ts"].map(|path| replay.holds_same_primary(held, path));
            assert_eq!(kept, [false, true], "{old} to {new}");
            let cold = resolve_apart("typescript", &after);
            assert_eq!(format!("{next:?}"), format!("{cold:?}"));
        }
    }
}

#[test]
fn a_changed_shared_constant_runs_only_its_importers_again() {
    const OWNER: &str = "export class One { go() {} } export class Two { go() {} }
        export const shared = new One();";
    let mut sources = vec![
        ("owner.ts".to_owned(), OWNER.to_owned()),
        (
            "apart.ts".to_owned(),
            "export function apart() {}".to_owned(),
        ),
    ];
    for index in 0..8 {
        sources.push((
            format!("reader{index}.ts"),
            "import { shared } from './owner'; export function run() { shared.go(); }".to_owned(),
        ));
    }
    let borrowed: Vec<_> = sources
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let before = parse_sources(&borrowed);
    let edited = OWNER.replace("new One()", "new Two()");
    let mut after = before.clone();
    after[0] = parse_sources(&[("owner.ts", edited.as_str())]).remove(0);
    let (graph, first) = publish("typescript", &before, None);
    let held = first.replay.as_deref().expect("a retained replay");
    let (_, mut next) = publish("typescript", &after, Some((&graph, held)));
    let replay = next.replay.take().expect("a retained replay");
    let readers = (0..8)
        .filter(|index| !replay.holds_same_primary(held, &format!("reader{index}.ts")))
        .count();
    assert_eq!(readers, 8);
    assert!(replay.holds_same_primary(held, "apart.ts"));
    let cold = resolve_apart("typescript", &after);
    assert_eq!(format!("{next:?}"), format!("{cold:?}"));
}
