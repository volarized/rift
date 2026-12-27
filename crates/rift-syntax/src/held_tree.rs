//! The parse tree of one source, kept so the next edit of that source parses what it changed.
//!
//! The edit is the region between the common prefix and the common suffix of the text the tree
//! was parsed from and the new text. Any two texts have one, so a held tree answers for every
//! later text of its file: neither a revision nor a digest names it.
//!
//! A tree with a syntax error depends on the edits that led to it, because the parser repairs
//! what it meets. Only a tree without one is held, and only an edited parse without one is
//! taken. Any other text is parsed whole, so the facts of a text never depend on the texts
//! before it.

use tree_sitter::{InputEdit, Parser, Point, Tree};

use crate::EditShift;

/// The last tree without a syntax error that one file's sources were parsed to.
///
/// The value starts empty. [`SyntaxProvider::analyze_held`](crate::SyntaxProvider::analyze_held)
/// fills it and reads it back.
#[derive(Debug, Default)]
pub struct HeldTree(Option<ParsedText>);

/// One tree and the text the parser read for it.
#[derive(Debug)]
struct ParsedText {
    text: Box<str>,
    tree: Tree,
}

impl HeldTree {
    /// Whether no tree is held.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// Parses `text`, reusing what the edit since the held tree left unchanged.
    fn parse(&mut self, parser: &mut Parser, text: &str) -> Option<Tree> {
        let tree = match self
            .0
            .as_ref()
            .and_then(|parsed| parsed.reparse(parser, text))
        {
            Some(tree) => tree,
            None => parser.parse(text, None)?,
        };
        if !tree.root_node().has_error() {
            self.0 = Some(ParsedText {
                text: text.into(),
                tree: tree.clone(),
            });
        }
        Some(tree)
    }
}

impl ParsedText {
    /// The tree of `text` parsed from this one; `None` when it holds a syntax error or
    /// `parser` reads another grammar.
    fn reparse(&self, parser: &mut Parser, text: &str) -> Option<Tree> {
        if !parser
            .language()
            .is_some_and(|language| *language == *self.tree.language())
        {
            return None;
        }
        let Some(edit) = input_edit(&self.text, text) else {
            return Some(self.tree.clone());
        };
        let mut edited = self.tree.clone();
        edited.edit(&edit);
        parser
            .parse(text, Some(&edited))
            .filter(|tree| !tree.root_node().has_error())
    }
}

/// Parses `text` whole, or through the tree `held` keeps.
pub(crate) fn parse(parser: &mut Parser, text: &str, held: Option<&mut HeldTree>) -> Option<Tree> {
    match held {
        Some(held) => held.parse(parser, text),
        None => parser.parse(text, None),
    }
}

/// The one changed region between two texts, or `None` for equal ones. Both ends are moved
/// outward to a character boundary of both texts.
fn input_edit(old: &str, new: &str) -> Option<InputEdit> {
    let shift = EditShift::between(old, new)?;
    let mut start = usize::try_from(shift.prefix()).ok()?;
    while !(old.is_char_boundary(start) && new.is_char_boundary(start)) {
        start -= 1;
    }
    let mut suffix = usize::try_from(shift.suffix()).ok()?;
    while !(old.is_char_boundary(old.len() - suffix) && new.is_char_boundary(new.len() - suffix)) {
        suffix -= 1;
    }
    let (old_end, new_end) = (old.len() - suffix, new.len() - suffix);
    let start_position = point_after(Point::default(), &old[..start]);
    Some(InputEdit {
        start_byte: start,
        old_end_byte: old_end,
        new_end_byte: new_end,
        start_position,
        old_end_position: point_after(start_position, &old[start..old_end]),
        new_end_position: point_after(start_position, &new[start..new_end]),
    })
}

/// The position after `text` when it starts at `from`. Columns count bytes.
fn point_after(from: Point, text: &str) -> Point {
    match text.rfind('\n') {
        None => Point {
            row: from.row,
            column: from.column + text.len(),
        },
        Some(last) => Point {
            row: from.row + text.matches('\n').count(),
            column: text.len() - last - 1,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SyntaxLimits, SyntaxProvider, SyntaxSource, registry};
    use rift_core::ProjectPath;

    /// Rounds of random edits per language. Each changes one declaration and then breaks the
    /// result in a few places.
    const ROUNDS: usize = 120;
    const BROKEN_EDITS_MAX: usize = 3;
    /// Pieces that leave most sources with a syntax error at a random place.
    const BROKEN: &[&str] = &[
        "{", "}", "(", ")", "\"", "'", "/*", "\n  ", "é", "=", "#", "`",
    ];

    /// A fixed xorshift sequence, so a failure names the same text on every run.
    struct Sequence(u64);

    impl Sequence {
        fn below(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 % bound as u64).expect("bounded value")
        }

        /// The start, the end or any place between them.
        fn place(&mut self, end: usize) -> usize {
            match self.below(4) {
                0 => 0,
                1 => end,
                _ => self.below(end + 1),
            }
        }
    }

    /// Analyzes `text` through `held` and checks the answer against a parse without it.
    /// Returns whether the held tree answered.
    fn analyzed_as_fresh(
        provider: &dyn SyntaxProvider,
        path: &ProjectPath,
        text: &str,
        held: &mut HeldTree,
    ) -> bool {
        let source = SyntaxSource {
            path,
            text,
            identity: None,
        };
        let grammar = crate::SyntaxNames::new(provider.language())
            .expect("a shipped language")
            .grammar();
        let mut parser = Parser::new();
        parser.set_language(grammar).expect("a shipped grammar");
        let edited = held
            .0
            .as_ref()
            .and_then(|parsed| parsed.reparse(&mut parser, text));
        let whole = parser.parse(text, None).expect("a parse");
        if let Some(edited) = &edited {
            assert_eq!(
                edited.root_node().to_sexp(),
                whole.root_node().to_sexp(),
                "{path:?}:\n{text}"
            );
        }
        let limits = SyntaxLimits::DEFAULT;
        assert_eq!(
            provider.analyze_held(source, limits, held).expect("facts"),
            provider.analyze(source, limits).expect("facts"),
            "{path:?}:\n{text}"
        );
        edited.is_some()
    }

    fn random_edits_equal_fresh_parses(path: &str, declarations: &[&str]) {
        let path = ProjectPath::new(path).expect("a project path");
        let extension = path.as_ref().extension().and_then(|name| name.to_str());
        let provider = registry::provider_for_extension(extension.expect("an extension"))
            .expect("a shipped provider");
        let mut sequence = Sequence(88_172_645_463_325_252);
        let mut held = HeldTree::default();
        let mut file: Vec<&str> = declarations.repeat(3);
        let mut reused = 0;
        analyzed_as_fresh(provider, &path, &file.concat(), &mut held);
        for _ in 0..ROUNDS {
            let piece = declarations[sequence.below(declarations.len())];
            match sequence.below(3) {
                0 => file.insert(sequence.place(file.len()), piece),
                1 if file.len() > declarations.len() => {
                    file.remove(sequence.place(file.len() - 1));
                }
                _ => {
                    let place = sequence.place(file.len() - 1);
                    file[place] = piece;
                }
            }
            let valid = file.concat();
            reused += usize::from(analyzed_as_fresh(provider, &path, &valid, &mut held));
            let mut broken = valid;
            for _ in 0..sequence.below(BROKEN_EDITS_MAX + 1) {
                let start = broken.floor_char_boundary(sequence.place(broken.len()));
                let end = broken.floor_char_boundary(start + sequence.below(12));
                broken.replace_range(start..end, BROKEN[sequence.below(BROKEN.len())]);
                analyzed_as_fresh(provider, &path, &broken, &mut held);
            }
        }
        assert_eq!(reused, ROUNDS, "every valid source follows a held tree");
    }

    #[test]
    fn random_edits_of_rust_equal_fresh_parses() {
        random_edits_equal_fresh_parses(
            "src/lib.rs",
            &[
                "/// Adds é.\npub fn add(left: u32, right: u32) -> u32 {\n    left + right\n}\n\n",
                "pub struct Point<T> {\n    pub x: T,\n    y: Vec<T>,\n}\n\n",
                "impl<T: Clone> Point<T> {\n    fn x(&self) -> T {\n        let x = &self.x;\n        x.clone()\n    }\n}\n\n",
                "mod inner {\n    use super::Point;\n    pub const ORIGIN: &str = r#\"0 \"0\"#;\n    fn at() { println!(\"{ORIGIN}\"); }\n}\n\n",
                "#[derive(Debug)]\nenum Shape {\n    Dot,\n    Line { from: u8, to: u8 },\n}\n\n",
                "impl Default for Shape {\n    fn default() -> Self { Self::Dot }\n}\n\n",
                "// A comment 'a.\ntrait Area: Sized {\n    fn area(&self) -> f64;\n}\n\n",
            ],
        );
    }

    #[test]
    fn random_edits_of_typescript_equal_fresh_parses() {
        let declarations = [
            "/** Adds é. */\nexport function add(left: number, right = 1): number {\n  return left + right\n}\n\n",
            "export interface Point<T> {\n  x: T;\n  readonly y?: T[];\n}\n\n",
            "export class Shape extends Base<Point<number>> {\n  #name = `a${1 + 2}b`;\n  area(): number { return this.#name.length }\n}\n\n",
            "import { type Base, other as renamed } from \"./base\";\n",
            "export type Names = keyof Point<string> | \"x\";\n",
            "const pattern = /a[/]b/g, half = 4 / 2;\n",
            "export default (value: unknown) => value as string;\n",
            "namespace Inner {\n  export const value = { a: 1, get b() { return 2; } };\n}\n",
        ];
        random_edits_equal_fresh_parses("src/point.ts", &declarations);
    }

    /// The scanner reads `<` as an element, a type argument or an operator by what is before
    /// it, and the text of an element up to the next brace or tag.
    #[test]
    fn random_edits_of_tsx_equal_fresh_parses() {
        random_edits_equal_fresh_parses(
            "src/view.tsx",
            &[
                "export const View = (props: Props) => <ul className=\"a\">{props.items.map(item => <li key={item}>{`n${item}`} text</li>)}</ul>;\n",
                "function Row({ name }: { name: string }) {\n  return (\n    <>\n      <b title='x'>é {name} &amp; more</b>\n      <input disabled />\n    </>\n  );\n}\n\n",
                "const less = 1 < 2, more = (a: number) => a > 1;\n",
                "export class Panel extends Base<Props> {\n  render() { return <Row.Cell {...this.props} />; }\n}\n\n",
                "// A comment <b>.\n",
            ],
        );
    }

    #[test]
    fn random_edits_of_python_equal_fresh_parses() {
        let declarations = [
            "def add(left: int, right: int = 1) -> int:\n    \"\"\"Adds é.\"\"\"\n    return left + right\n\n\n",
            "class Point(Base):\n    x: int = 0\n\n    @property\n    def y(self):\n        if self.x:\n            return f\"{self.x!r} y\"\n        return None\n\n\n",
            "from .base import Base, other as renamed\n",
            "try:\n    import fast\nexcept ImportError:\n    fast = None\n",
            "VALUES = [\n    1,\n    2,\n]\n",
            "for index in range(3):\n    total = index\n# A comment.\n",
            "async def read(*names, **options):\n    async with open(names) as file:\n        return [line async for line in file]\n\n\n",
        ];
        random_edits_equal_fresh_parses("pkg/point.py", &declarations);
        // The scanner measures the indentation after either line end.
        let windows = declarations.map(|text| text.replace('\n', "\r\n"));
        random_edits_equal_fresh_parses("pkg/point.py", &windows.each_ref().map(String::as_str));
    }

    /// Two checkouts share the tree of a path, so each text follows the other's, with more than
    /// one place edited between them. A byte order mark comes and goes with a text.
    #[test]
    fn texts_of_two_checkouts_equal_fresh_parses() {
        let files = [
            (
                "pkg/point.py",
                [
                    "class Point:\n    def x(self):\n        return f\"{self}\"\n\nend = 1\n",
                    "\u{feff}class Line:\n  if True:\n    def x(self):\n        return 1\n\nend = [\n1]\n",
                ],
            ),
            (
                "src/view.tsx",
                [
                    "const a = `x${b}`;\nexport const View = () => <p>{a}</p>;\n",
                    "\u{feff}const a = /x`/;\nexport const View = () => <p title=\"`\">a</p>;\nf<T>(a);\n",
                ],
            ),
            (
                "src/lib.rs",
                [
                    "const A: &str = r#\"a\"#;\nfn end() {}\n",
                    "\u{feff}const A: &str = r##\"a\"#\"##;\n/* b /* c */ */\nfn end() { A; }\n",
                ],
            ),
        ];
        for (path, texts) in files {
            let path = ProjectPath::new(path).expect("a project path");
            let extension = path.as_ref().extension().and_then(|name| name.to_str());
            let provider = registry::provider_for_extension(extension.expect("an extension"))
                .expect("a shipped provider");
            let mut held = HeldTree::default();
            for text in texts.repeat(2) {
                analyzed_as_fresh(provider, &path, text, &mut held);
            }
        }
    }

    #[test]
    fn random_edits_of_java_and_kotlin_equal_fresh_parses() {
        random_edits_equal_fresh_parses(
            "src/Point.java",
            &[
                "/** A point é. */\npublic class Point<T> {\n    private T x;\n    public T x() { return x; }\n}\n\n",
                "interface Area { double area(int scale); }\n\n",
                "enum Shape { DOT, LINE; int size() { return 1; } }\n\n",
                "record Pair(int left, int right) {}\n\n",
            ],
        );
        random_edits_equal_fresh_parses(
            "src/Point.kt",
            &[
                "/** A point é. */\nclass Point(val x: Int) {\n    fun area(): Int {\n        return x * 2\n    }\n}\n\n",
                "interface Area {\n    fun area(): Double\n}\n\n",
                "fun add(left: Int, right: Int = 1): Int = left + right\n\n",
                "val name: String = \"a${1 + 2}b\"\n\n",
            ],
        );
    }

    #[test]
    fn a_blanked_const_trait_follows_the_held_tree() {
        let provider = registry::provider_for_extension("rs").expect("the Rust provider");
        let path = ProjectPath::new("src/lib.rs").expect("a project path");
        let mut held = HeldTree::default();
        for text in [
            "struct Dot;\nimpl Default for Dot {\n    fn default() -> Self { Dot }\n}\n",
            "struct Dot;\nconst impl Default for Dot {\n    fn default() -> Self { Dot }\n}\n",
            "struct Dot;\nconst impl Default for Dot {\n    fn default() -> Self { Self }\n}\n",
            "struct Dot;\nimpl Default for Dot {\n    fn default() -> Self { Self }\n}\n",
        ] {
            let source = SyntaxSource {
                path: &path,
                text,
                identity: None,
            };
            let limits = SyntaxLimits::DEFAULT;
            assert_eq!(
                provider
                    .analyze_held(source, limits, &mut held)
                    .expect("facts"),
                provider.analyze(source, limits).expect("facts"),
                "{text}"
            );
            assert!(!held.is_empty(), "the source parses without an error");
        }
    }

    #[test]
    fn an_edit_ends_on_character_boundaries_of_both_texts() {
        // The two letters share their first byte.
        let edit = input_edit("a\nbéc\n", "a\nbèc\n").expect("an edit");
        assert_eq!(
            (edit.start_byte, edit.old_end_byte, edit.new_end_byte),
            (3, 5, 5)
        );
        assert_eq!(edit.start_position, Point { row: 1, column: 1 });
        assert_eq!(edit.old_end_position, Point { row: 1, column: 3 });
        // These share their last byte.
        let edit = input_edit("aéc", "a\u{429}c").expect("an edit");
        assert_eq!(
            (edit.start_byte, edit.old_end_byte, edit.new_end_byte),
            (1, 3, 3)
        );
        assert_eq!(input_edit("same", "same"), None);
    }
}
