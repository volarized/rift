//! The invalid declarations an analysis keeps equal the ones a fresh parse answers.

use std::collections::BTreeSet;

use rift_core::ProjectPath;

use super::SyntaxDocument;
use crate::{ByteRange, HeldTree, SyntaxLimits, SyntaxProvider, SyntaxSource, registry};

/// Pieces that leave most sources with a syntax error where they are put.
const BROKEN: &[&str] = &["{", ")", "\"", "<", " = ", "\n  : "];
/// Places of one source that are cut or broken.
const PLACES: usize = 12;

/// One source without a syntax error for every language whose analysis asks for invalid
/// declarations, and for some a broken one with an invalid declaration.
const SOURCES: &[(&str, &str, Option<&str>)] = &[
    (
        "main.py",
        "import os\n\nclass Store:\n    size = 1\n\n    def read(self, key):\n        return [item for item in key]\n\n\
         @wrap\ndef load(path: str = \"a\") -> int:\n    return 1\n",
        Some("def ok():\n    pass\ndef broken(: pass\nclass Fine:\n    pass\n"),
    ),
    (
        "main.pyi",
        "from typing import overload\n@overload\ndef read(key: int) -> int: ...\n@overload\ndef read(key: str) -> str: ...\n",
        None,
    ),
    (
        "main.ts",
        "interface Task<T> extends Base<T> { value: T }\n\
         type Alias = { left: string; right(): void };\nexport class Item {\n  size = 1;\n  read(key: string) { return key; }\n}\n\
         export const make = (key: number) => { return key; };\nnamespace Inner { export function run() {} }\n",
        Some("interface Broken<out T> extends { value: T }\n"),
    ),
    (
        "main.tsx",
        "interface Props<T> { value: T }\nexport function View(props: Props<string>) { return <div>{props.value}</div>; }\n",
        None,
    ),
    (
        "main.js",
        "import { other } from './other.js';\nexport class Item { size = 1; read(key) { return key; } }\n\
         function load(path) { return other(path); }\nconst make = (key) => { return key; };\nexports.load = load;\n",
        None,
    ),
    (
        "src/main.rs",
        "macro_rules! made { ($name:ident) => { fn $name() {} }; }\nmade!(first);\n\
         pub struct Store<T> where T: Clone { size: T }\nimpl<T: Clone> Store<T> { pub fn read(&self) -> usize { 1 } }\n\
         mod inner { pub const SIZE: usize = 1; }\nfn main() { let value = vec![1]; drop(value); }\n",
        Some("mod container { pub fn ok() {} pub fn broken(x: ) {} }"),
    ),
    (
        "main.json",
        "{\"name\": \"rift\", \"list\": [1, 2], \"nested\": {\"key\": true}}\n",
        None,
    ),
    (
        "main.yaml",
        "name: rift\nlist: [1, 2]\nnested:\n  key: true\n  other: \"text\"\n",
        None,
    ),
    (
        "main.toml",
        "name = \"rift\"\n[package]\nlist = [1, 2]\n[[entry]]\nkey = true\n",
        None,
    ),
    (
        "main.md",
        "# Title\n\ntext `code`\n\n## Part\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n",
        None,
    ),
];

fn provider_of(path: &ProjectPath) -> &'static dyn SyntaxProvider {
    let extension = path.as_ref().extension().and_then(|name| name.to_str());
    registry::provider_for_extension(extension.expect("an extension")).expect("a shipped provider")
}

/// The invalid declarations of `document` as a fresh parse of `source` answers them.
fn fresh(document: &SyntaxDocument, source: SyntaxSource<'_>) -> BTreeSet<ByteRange> {
    provider_of(document.path())
        .invalid_declarations(source, SyntaxLimits::DEFAULT, &document.facts.item_ranges())
        .expect("declaration validation")
}

/// Analyzes `text` alone and through `held`, and compares the answers both keep, with and
/// without package bindings, with a fresh parse. Returns how many declarations are invalid.
fn kept_as_fresh(path: &ProjectPath, text: &str, held: &mut HeldTree) -> usize {
    let source = SyntaxSource {
        path,
        text,
        identity: None,
    };
    let provider = provider_of(path);
    let limits = SyntaxLimits::DEFAULT;
    let mut invalid = 0;
    for (through_held, packaged) in [(false, true), (false, false), (true, true), (true, false)] {
        let document = if through_held {
            provider.analyze_held(source, limits, held)
        } else {
            provider.analyze(source, limits)
        }
        .expect("facts");
        let document = if packaged {
            document
        } else {
            document.without_package_bindings()
        };
        let expected = fresh(&document, source);
        invalid = invalid.max(expected.len());
        let facts = document.into_facts();
        // A clone holds no answer and parses the source.
        assert_eq!(
            facts.as_ref().clone().invalid_declarations(source, limits),
            Some(expected.clone()),
            "{path:?}:\n{text}"
        );
        let kept = facts.invalid_declarations.0.get();
        if facts.has_errors() {
            assert_eq!(kept, Some(&(limits, Some(expected))), "{path:?}:\n{text}");
        } else {
            assert_eq!(kept, None, "{path:?}:\n{text}");
        }
    }
    invalid
}

/// The character boundaries `text` is cut or broken at.
fn places(text: &str) -> impl Iterator<Item = usize> {
    (0..=PLACES).map(move |place| text.floor_char_boundary(text.len() * place / PLACES))
}

#[test]
fn an_analysis_keeps_the_invalid_declarations_a_fresh_parse_answers() {
    for (path, valid, broken) in SOURCES {
        let path = ProjectPath::new(*path).expect("a project path");
        let mut held = HeldTree::default();
        assert_eq!(kept_as_fresh(&path, valid, &mut held), 0, "{path:?}");
        if let Some(broken) = broken {
            assert_ne!(kept_as_fresh(&path, broken, &mut held), 0, "{path:?}");
        }
        for place in places(valid) {
            // Half written, then broken in the middle, then repaired.
            kept_as_fresh(&path, &valid[..place], &mut held);
            for piece in BROKEN {
                let text = format!("{}{piece}{}", &valid[..place], &valid[place..]);
                kept_as_fresh(&path, &text, &mut held);
            }
            assert_eq!(kept_as_fresh(&path, valid, &mut held), 0, "{path:?}");
        }
    }
}

/// Recovery leaves out the body that holds the error. Validation reads the same tree.
#[test]
fn a_recovered_document_keeps_the_answer_of_its_recovered_tree() {
    let signatures = "  <T extends Before, U extends number>(\n    data: T,\n    status?: U\n  ): Wrapped<T, U, 'body'\n  \
                      <T extends null, U extends number>(\n    data: T,\n    status?: U\n  ): Wrapped<null, U, 'body'>\n";
    let tail = "export class Item {\n  value = 1\n  read() { return this.value }\n}\n";
    let recovered = format!("export interface Respond {{\n{signatures}}}\n{tail}");
    for text in [
        recovered.clone(),
        format!("export interface Respond {{\n{signatures}{tail}"),
        format!(") ) )\n{recovered}"),
        format!("{recovered}export function tail() {{ return ) ) ) }}\n"),
        // The grammar reads this name as a prefix, and a second parse tells them apart.
        "export { type, value as other } from './names';\nexport class Item {}\n".to_owned(),
        "export { type, value as other } from './names';\nexport class Item {\n".to_owned(),
    ] {
        for path in ["main.ts", "main.tsx", "main.js"] {
            let path = ProjectPath::new(path).expect("a project path");
            kept_as_fresh(&path, &text, &mut HeldTree::default());
        }
    }
}

/// Other limits than those of the analysis are answered from the source.
#[test]
fn a_kept_answer_serves_only_the_limits_of_its_analysis() {
    let path = ProjectPath::new("main.py").expect("a project path");
    let source = SyntaxSource {
        path: &path,
        text: "def ok():\n    pass\ndef broken(: pass\n",
        identity: None,
    };
    let limits = SyntaxLimits::new(1 << 10, 1 << 10, 64).expect("positive bounds");
    let document = provider_of(&path).analyze(source, limits).expect("facts");
    let expected = fresh(&document, source);
    let facts = document.into_facts();
    assert_eq!(
        facts.invalid_declarations.0.get(),
        Some(&(limits, Some(expected.clone())))
    );
    assert_eq!(
        facts.invalid_declarations(source, SyntaxLimits::DEFAULT),
        Some(expected)
    );
    let strict = SyntaxLimits::new(1, 1 << 10, 64).expect("positive bounds");
    assert_eq!(facts.invalid_declarations(source, strict), None);
}
