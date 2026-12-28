//! The names a source file writes, in code, strings and comments.

use super::{ByteRange, SyntaxDocument};
use crate::ShippedLanguage;
use crate::ecmascript::EcmaScriptKeyword;
use crate::rust::RustKeyword;

impl SyntaxDocument {
    /// The range of every name in `source`, the text of this document, in source order.
    ///
    /// Strings and comments hold names too: a format string names variables, a quoted key
    /// names a property, a documentation comment names types. Each word there is one name, and
    /// so is the whole text of an ECMAScript string, or a number there that is a key. A
    /// keyword is none, nor is `this`, which refers to an instance, except where it calls
    /// another constructor.
    #[must_use]
    pub fn written_names(&self, source: &str) -> Vec<ByteRange> {
        let ecmascript =
            ShippedLanguage::of(self.language()).is_some_and(ShippedLanguage::is_ecmascript);
        let elements = self.syntax_elements();
        let mut holds = vec![false; elements.len()];
        for parent in elements.iter().filter_map(|element| element.parent) {
            holds[parent] = true;
        }
        let mut names = Vec::new();
        for (index, element) in elements.iter().enumerate() {
            let (kind, range) = (element.kind, element.range);
            let leaf = !holds[index];
            let parent = element.parent.map(|parent| elements[parent].kind);
            // Between their children these hold bare words: text, or tokens of which a few
            // are names.
            let is_name: Option<fn(&str) -> bool> = match kind {
                "this" if parent == Some("explicit_constructor_invocation") => Some(|_| true),
                "this" | "this_type" | "this_expression" | "jsx_text" | "escape_sequence" => {
                    continue;
                }
                _ if leaf && is_keyword_alone(kind) => continue,
                "token_tree" | "token_repetition" => Some(names_in_macro),
                "import_specifier" | "export_specifier" => {
                    Some(|word| EcmaScriptKeyword::Default.matches(word))
                }
                _ if leaf || kind.contains("string") || kind.contains("comment") => Some(|_| true),
                _ => None,
            };
            let whole = kind.contains("identifier")
                || (ecmascript
                    && (kind == "string_fragment"
                        || (kind == "number" && parent.is_some_and(holds_key))));
            if leaf && whole {
                names.push(range);
            } else if let Some(is_name) = is_name {
                // What the children do not cover: an escape or a value inside a string is one.
                let mut start = range.start;
                let within = elements[index + 1..]
                    .iter()
                    .take_while(|next| next.range.start < range.end);
                for child in within.filter(|next| next.parent == Some(index)) {
                    words(source, start..child.range.start, is_name, &mut names);
                    start = child.range.end;
                }
                words(source, start..range.end, is_name, &mut names);
            }
        }
        names.sort_unstable();
        names.dedup();
        names
    }
}

/// Whether a node of `kind` without children is a keyword on its own, such as a bare `return`,
/// `break` or `private`.
fn is_keyword_alone(kind: &str) -> bool {
    kind == "modifiers"
        || ["_statement", "_expression", "_modifier"]
            .iter()
            .any(|end| kind.ends_with(end))
}

/// Whether an ECMAScript number below a node of `kind` can be the key of a property.
fn holds_key(kind: &str) -> bool {
    matches!(
        kind,
        "pair"
            | "pair_pattern"
            | "subscript_expression"
            | "literal_type"
            | "computed_property_name"
            | "property_signature"
            | "public_field_definition"
            | "field_definition"
            | "method_definition"
            | "method_signature"
    )
}

/// The keywords Rust also takes as names, which stay plain tokens in the input of a macro.
fn names_in_macro(word: &str) -> bool {
    matches!(
        RustKeyword::parse(word),
        Some(RustKeyword::Default | RustKeyword::Gen | RustKeyword::Union)
    )
}

/// Adds the words of `source` in `range` that `is_name` accepts to `names`; a word that starts
/// with a digit is a number.
fn words(
    source: &str,
    range: std::ops::Range<u64>,
    is_name: fn(&str) -> bool,
    names: &mut Vec<ByteRange>,
) {
    let bounds = usize::try_from(range.start)
        .ok()
        .zip(usize::try_from(range.end).ok());
    let Some(text) = bounds.and_then(|(from, to)| source.get(from..to)) else {
        return;
    };
    let mut at = range.start;
    for word in text.split_inclusive(|letter: char| !in_word(letter)) {
        let name = word.trim_end_matches(|letter: char| !in_word(letter));
        if name.starts_with(|first: char| !first.is_numeric()) && is_name(name) {
            names.push(ByteRange {
                start: at,
                end: at + name.len() as u64,
            });
        }
        at += word.len() as u64;
    }
}

fn in_word(letter: char) -> bool {
    letter.is_alphanumeric() || matches!(letter, '_' | '$')
}

#[cfg(test)]
mod tests {
    use rift_core::ProjectPath;

    use crate::{SyntaxLimits, SyntaxSource, registry};

    fn names(extension: &str, source: &str) -> Vec<String> {
        let path = ProjectPath::new(format!("file.{extension}")).expect("source path");
        let document = registry::provider_for_extension(extension)
            .expect("shipped provider")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: None,
                },
                SyntaxLimits::default(),
            )
            .expect("source parses");
        let text = |range: crate::ByteRange| {
            let from = usize::try_from(range.start).expect("offset");
            let to = usize::try_from(range.end).expect("offset");
            source[from..to].to_owned()
        };
        document
            .written_names(source)
            .into_iter()
            .map(text)
            .collect()
    }

    #[test]
    fn every_place_of_a_name_is_found() {
        for (extension, source, expected) in [
            // A value, a field, a pattern, a macro argument and a type.
            (
                "rs",
                "fn f(h: &Held) { let Held { size } = h; check!(h.size, LIMIT); g::<Self>() }",
                &["Held", "size", "LIMIT", "g", "Self"][..],
            ),
            // Names in a format string, also around an escape.
            (
                "rs",
                "fn f() { print!(\"{limit}\\n{other:>width$}\"); }",
                &["limit", "other"][..],
            ),
            (
                "rs",
                "/// See [`Held`].\nfn f() { r#type() }",
                &["Held", "r#type"][..],
            ),
            // A keyword that is a name here.
            (
                "rs",
                "fn f() { check!(Held::default(), 1) }",
                &["Held", "default"][..],
            ),
            (
                "ts",
                "export { default as held } from './a'; export { default } from './b';",
                &["default", "held", "./a", "default", "./b"][..],
            ),
            (
                "ts",
                "const a = held['dry-run']; import { b as c } from './d';",
                &["held", "dry-run", "b", "c", "./d"][..],
            ),
            // A number is the name of a property.
            (
                "ts",
                "const a = { 404: 'gone' }; const b = a[404]; const { 404: c } = a;",
                &["a", "404", "gone", "b", "a", "404", "404", "c", "a"][..],
            ),
            (
                "ts",
                "interface A { 1: B } type C = A[2]; class D { 3 = 4; }",
                &["A", "1", "B", "C", "A", "2", "D", "3"][..],
            ),
            // One constructor calls another.
            (
                "java",
                "class A { A() { this(1); } A(int size) {} }",
                &["A", "A", "this", "A", "size"][..],
            ),
            (
                "tsx",
                "const a = <Held size={b['dry-run']} />;",
                &["Held", "size", "b", "dry-run"][..],
            ),
            (
                "js",
                "/** @type {Held} */\nexport const a = b.c;",
                &["Held", "a", "b", "c"][..],
            ),
            (
                "py",
                "def f(a: 'Held') -> None:\n    return f'{size}\\n' + a.name\n",
                &["Held", "size", "name"][..],
            ),
        ] {
            let found = names(extension, source);
            // In source order, so that a name listed twice stands at two places.
            let mut rest = found.iter();
            for name in expected {
                assert!(rest.any(|one| one == name), "{name}: {found:?}");
            }
        }
    }

    #[test]
    fn a_keyword_a_number_and_an_instance_are_no_names() {
        let rust = names(
            "rs",
            "fn f() -> u32 { check!(match 1); return 0x1f + 12u32; }",
        );
        assert_eq!(rust, ["f", "u32", "check"]);
        let typescript = names("ts", "class A { b() { return this.c; } }");
        assert_eq!(typescript, ["A", "b", "c"]);
        let alone = "class A { private override b() { if (c) return; d(1 + 2); } }";
        assert_eq!(names("ts", alone), ["A", "b", "c", "d"]);
        let rust = names("rs", "fn f() { loop { if a { break } continue; } }");
        assert_eq!(rust, ["f", "a"]);
        let java = names("java", "class A { private static B b; }");
        assert_eq!(java, ["A", "B", "b"]);
    }
}
