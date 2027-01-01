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
//!
//! The walk of a held tree is kept beside it, and the next one follows it from the bytes the
//! edit and the parse changed. The walk of a text with a syntax error follows it as well, over
//! a tree parsed whole, and leaves it for the texts after it.

use tree_sitter::{InputEdit, Parser, Point, Tree};

use crate::extract::{Change, EditedWalk, KeptWalk, Walks};
use crate::{EditShift, SyntaxLimits};

/// The last tree without a syntax error that one file's sources were parsed to.
///
/// The value starts empty. [`SyntaxProvider::analyze_held`](crate::SyntaxProvider::analyze_held)
/// fills it and reads it back.
#[derive(Debug, Default)]
pub struct HeldTree {
    parsed: Option<ParsedText>,
    /// Whether the text parsed last is the held one.
    current: bool,
    /// The walk of the text held before that one, until the held one is walked.
    previous: Option<KeptWalk>,
    /// What changed between the last walked text and the one parsed last.
    change: Option<Change>,
    /// Whether the walk of the text parsed last followed an earlier one.
    #[cfg(test)]
    followed: bool,
}

/// One tree and the text the parser read for it.
#[derive(Debug)]
struct ParsedText {
    text: Box<str>,
    tree: Tree,
    walk: Option<KeptWalk>,
}

impl HeldTree {
    /// Whether no tree is held.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.parsed.is_none()
    }

    /// Length of the actual retained text, which can predate an unsuccessful parse.
    #[must_use]
    pub fn source_bytes(&self) -> usize {
        self.parsed.as_ref().map_or(0, |parsed| parsed.text.len())
    }

    /// Estimated tree storage. Tree-sitter reports descendants but no allocation size.
    /// Allow a heap subtree and child slot per descendant, including anonymous tokens.
    #[must_use]
    pub fn tree_bytes(&self) -> usize {
        self.parsed.as_ref().map_or(0, |parsed| {
            parsed
                .tree
                .root_node()
                .descendant_count()
                .saturating_mul(128)
        })
    }

    /// Bytes of the rows kept to walk the next text.
    #[must_use]
    pub fn row_bytes(&self) -> usize {
        let walk = self.parsed.as_ref().and_then(|parsed| parsed.walk.as_ref());
        walk.map_or(0, KeptWalk::retained_bytes)
            .saturating_add(self.previous.as_ref().map_or(0, KeptWalk::retained_bytes))
    }

    /// Drops the kept rows. The next text is walked whole.
    pub fn drop_rows(&mut self) {
        self.previous = None;
        if let Some(parsed) = &mut self.parsed {
            parsed.walk = None;
        }
    }

    /// Forgets what the text parsed last kept of the one before it, and keeps no rows of its
    /// own: its walk reads another text or tree than the one parsed here.
    pub(crate) fn leave_walk(&mut self) {
        self.previous = None;
        self.change = None;
        self.current = false;
    }

    /// The walk the text parsed last can follow, and the place for its own when it is held.
    pub(crate) fn walks(&mut self) -> Option<Walks<'_>> {
        let change = self.change.take();
        let parsed = self.parsed.as_mut()?;
        let (walk, kept) = if self.current {
            (self.previous.take(), Some(&mut parsed.walk))
        } else {
            // A later text without an error follows the kept walk again.
            (change.and_then(|_| parsed.walk.clone()), None)
        };
        Some(Walks {
            edited: change
                .zip(walk)
                .map(|(change, walk)| EditedWalk { change, walk }),
            kept,
            #[cfg(test)]
            followed: &mut self.followed,
        })
    }

    /// Parses `text`, reusing what the edit since the held tree left unchanged.
    fn parse(&mut self, parser: &mut Parser, text: &str, limits: SyntaxLimits) -> Option<Tree> {
        self.previous = None;
        self.change = None;
        self.current = false;
        #[cfg(test)]
        {
            self.followed = false;
        }
        let (tree, change) = if let Some((tree, change)) = self
            .parsed
            .as_ref()
            .and_then(|parsed| parsed.reparse(parser, text, limits))
        {
            (tree, Some(change))
        } else {
            let tree = parse_parts(parser, text, limits, None)?;
            let change = self
                .parsed
                .as_ref()
                .and_then(|parsed| parsed.change_to(&tree, text));
            (tree, change)
        };
        self.change = change;
        if !tree.root_node().has_error() {
            self.previous = self.parsed.take().and_then(|parsed| parsed.walk);
            self.current = true;
            self.parsed = Some(ParsedText {
                text: text.into(),
                tree: tree.clone(),
                walk: None,
            });
        }
        Some(tree)
    }
}

impl ParsedText {
    /// The tree of `text` parsed from this one, with what changed in it; `None` when it holds
    /// a syntax error or `parser` reads another grammar.
    fn reparse(
        &self,
        parser: &mut Parser,
        text: &str,
        limits: SyntaxLimits,
    ) -> Option<(Tree, Change)> {
        if !parser
            .language()
            .is_some_and(|language| *language == *self.tree.language())
        {
            return None;
        }
        let Some((edited, edit)) = self.edited(text) else {
            // An equal text changed nothing up to its end.
            let end = text.len();
            let change = Change {
                start: end,
                old_end: end,
                new_end: end,
            };
            return Some((self.tree.clone(), change));
        };
        let tree = parse_parts(parser, text, limits, Some(&edited))
            .filter(|tree| !tree.root_node().has_error())?;
        let change = changed(&edited, &edit, &tree);
        Some((tree, change))
    }

    /// What changed between this tree and `tree`, which `text` was parsed to whole. `None` for
    /// a tree of another grammar and for equal texts.
    fn change_to(&self, tree: &Tree, text: &str) -> Option<Change> {
        if *tree.language() != *self.tree.language() {
            return None;
        }
        let (edited, edit) = self.edited(text)?;
        Some(changed(&edited, &edit, tree))
    }

    /// This tree with the places of `text`; `None` for the text it was parsed from.
    fn edited(&self, text: &str) -> Option<(Tree, InputEdit)> {
        let edit = input_edit(&self.text, text)?;
        let mut edited = self.tree.clone();
        edited.edit(&edit);
        Some((edited, edit))
    }
}

/// The bytes of `edit` and of the ranges whose structure differs between the edited tree and
/// the one of the new text.
fn changed(edited: &Tree, edit: &InputEdit, tree: &Tree) -> Change {
    let mut change = Change {
        start: edit.start_byte,
        old_end: edit.old_end_byte,
        new_end: edit.new_end_byte,
    };
    for range in edited.changed_ranges(tree) {
        change.cover(&(range.start_byte..range.end_byte));
    }
    change
}

/// Parses `text` whole, or through the tree `held` keeps.
pub(crate) fn parse(
    parser: &mut Parser,
    text: &str,
    limits: SyntaxLimits,
    held: Option<&mut HeldTree>,
) -> Option<Tree> {
    match held {
        Some(held) => held.parse(parser, text, limits),
        None => parse_parts(parser, text, limits, None),
    }
}

/// Feed one part at a time, keeping the parser stack and absolute positions across reads.
/// Tree-sitter can seek backwards and can skip over entire unchanged subtrees.
fn parse_parts(
    parser: &mut Parser,
    text: &str,
    limits: SyntaxLimits,
    old: Option<&Tree>,
) -> Option<Tree> {
    use crate::{SyntaxProgress, work::proceed};
    use std::ops::ControlFlow;
    let mut progress = |_: &tree_sitter::ParseState| {
        if proceed(SyntaxProgress::Parsing) {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    };
    let options = tree_sitter::ParseOptions::new().progress_callback(&mut progress);
    let tree = parser.parse_with_options(
        &mut |offset, _| input(text, offset, limits),
        old,
        Some(options),
    )?;
    proceed(SyntaxProgress::Parsed(tree.root_node().descendant_count())).then_some(tree)
}

/// The lexer needs a complete scalar even when it spans several one-byte parts.
/// A seek into a scalar (for example during recovery) still starts at the requested byte.
pub(crate) fn input(text: &str, offset: usize, limits: SyntaxLimits) -> &[u8] {
    let Some(rest) = text.as_bytes().get(offset..) else {
        return &[];
    };
    let end = offset
        .saturating_add(limits.source_bytes_max())
        .min(text.len());
    let boundary = text.floor_char_boundary(end);
    if boundary > offset {
        &rest[..boundary - offset]
    } else {
        &rest[..text.ceil_char_boundary(end) - offset]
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
    use crate::{SyntaxDocument, SyntaxLimits, SyntaxProvider, SyntaxSource, registry};
    use rift_core::ProjectPath;
    use std::ops::Range;

    #[test]
    fn input_edits_keep_both_equal_runs_across_many_blocks() {
        for offset in [0, 4095, 4096, 4097, 16384] {
            let prefix = "x".repeat(offset);
            let suffix = "y".repeat(16384 - offset);
            let edit = input_edit(
                &format!("{prefix}é{suffix}"),
                &format!("{prefix}è\n!{suffix}"),
            )
            .expect("edit");
            assert_eq!(edit.start_byte, offset);
            assert_eq!(edit.old_end_byte, offset + 2);
            assert_eq!(edit.new_end_byte, offset + 4);
            assert_eq!(edit.new_end_position, Point::new(1, 1));
        }
    }

    #[test]
    fn cancellation_stops_parser_walk_and_row_join() {
        use crate::{SyntaxProgress, with_syntax_work};
        use std::fmt::Write as _;
        let path = ProjectPath::new("source.rs").expect("path");
        let provider = registry::provider_for_extension("rs").expect("Rust");
        let mut text = String::new();
        for i in 0..2048 {
            writeln!(text, "fn item{i}() {{}}").expect("source");
        }
        let limits = SyntaxLimits::DEFAULT.for_index();
        let source = SyntaxSource {
            path: &path,
            text: &text,
            identity: None,
        };
        for stop in [
            SyntaxProgress::Parsing,
            SyntaxProgress::Walking,
            SyntaxProgress::Joining,
        ] {
            let mut held = HeldTree::default();
            if stop == SyntaxProgress::Joining {
                provider
                    .analyze_held(source, limits, &mut held)
                    .expect("held rows");
            }
            let changed = text.replace("item1000", "renamed");
            let result = with_syntax_work(
                move |stage| {
                    if stage == stop {
                        return rift_error::errors::index::workspace_cancelled().fail();
                    }
                    Ok(())
                },
                || {
                    provider.analyze_held(
                        SyntaxSource {
                            text: &changed,
                            ..source
                        },
                        limits,
                        &mut held,
                    )
                },
            );
            assert_eq!(
                result.expect_err("cancelled").slug(),
                rift_error::errors::index::workspace_cancelled::SLUG
            );
        }
    }

    #[test]
    fn secondary_walks_renew_their_allowances() {
        for (extension, text, names) in [
            (
                "rs",
                "macro_rules! id { ($i:item) => { $i } } id! { pub fn beacon() {} }",
                &["beacon"][..],
            ),
            (
                "rs",
                "pub trait Café: where for<'a> &'a Self: IntoIterator { fn open(&self); }",
                &["Café", "open"],
            ),
            ("c", "int a, b, c; int ***deep;", &["a", "b", "c", "deep"]),
        ] {
            let path = ProjectPath::new(format!("sample.{extension}")).expect("path");
            let provider = registry::provider_for_extension(extension).expect("provider");
            let source = SyntaxSource {
                path: &path,
                text,
                identity: None,
            };
            let limits = SyntaxLimits::new(16, 1, 1).expect("limits").for_index();
            let document = provider.analyze(source, limits).expect("indexed parts");
            assert!(!document.has_errors(), "{text}");
            for name in names {
                assert!(
                    document.symbols().iter().any(|row| row.name == *name),
                    "{name}"
                );
            }
            assert_eq!(
                document.symbols(),
                provider
                    .analyze(source, SyntaxLimits::default())
                    .expect("one part")
                    .symbols()
            );
        }
    }

    #[test]
    fn small_parts_keep_scopes_and_follow_edits_across_utf8_boundaries() {
        for (extension, text) in [
            (
                "rs",
                "fn start() { end(); }\nfn middle() { let _ = \"é🦊\"; }\nfn end() {}\n",
            ),
            (
                "ts",
                "function start() { end(); }\nfunction middle() { return \"é🦊\"; }\nfunction end() {}\n",
            ),
            (
                "py",
                "def start():\n    end()\ndef middle():\n    return \"é🦊\"\ndef end():\n    pass\n",
            ),
        ] {
            let path = ProjectPath::new(format!("sample.{extension}")).expect("path");
            let provider = registry::provider_for_extension(extension).expect("provider");
            let limits = SyntaxLimits::new(1, 2, 1)
                .expect("positive limits")
                .for_index();
            let mut held = HeldTree::default();
            let identity =
                rift_core::FileKey::released("fixture".into(), "1".into(), path.as_str().into());
            for (edit, text) in [
                text.to_owned(),
                text.replace('é', "éè"),
                text.replace("middle", "other"),
            ]
            .iter()
            .enumerate()
            {
                let source = SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(&identity),
                };
                let expected = provider
                    .analyze(source, SyntaxLimits::DEFAULT)
                    .expect("one part");
                let document = provider
                    .analyze_held(source, limits, &mut held)
                    .expect("parts");
                assert!(!document.has_errors(), "{extension}");
                assert_eq!(document.syntax_elements(), expected.syntax_elements());
                assert_eq!(document.symbols(), expected.symbols());
                assert_eq!(
                    document.facts().static_facts(),
                    expected.facts().static_facts()
                );
                assert_eq!(held.followed, edit != 0, "{extension} edit {edit}");
                let encoded = document.facts().encode().expect("encode");
                let restored = crate::SyntaxFacts::decode(text, identity.clone(), limits, &encoded)
                    .expect("restore");
                assert_eq!(&restored, document.facts());
            }
        }
    }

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

    /// What a text gives without a held tree. A test that comes back to a text keeps it.
    struct Fresh {
        text: String,
        structure: String,
        facts: SyntaxDocument,
    }

    impl Fresh {
        fn of(provider: &dyn SyntaxProvider, path: &ProjectPath, text: &str) -> Self {
            let whole = parser_of(provider).parse(text, None).expect("a parse");
            let source = SyntaxSource {
                path,
                text,
                identity: None,
            };
            Self {
                text: text.to_owned(),
                structure: whole.root_node().to_sexp(),
                facts: provider
                    .analyze(source, SyntaxLimits::DEFAULT)
                    .expect("facts"),
            }
        }
    }

    fn parser_of(provider: &dyn SyntaxProvider) -> Parser {
        let grammar = crate::SyntaxNames::new(provider.language())
            .expect("a shipped language")
            .grammar();
        let mut parser = Parser::new();
        parser.set_language(grammar).expect("a shipped grammar");
        parser
    }

    /// Analyzes `text` through `held` and checks the answer against a parse without it.
    /// Returns whether the held tree answered.
    fn analyzed_as_fresh(
        provider: &dyn SyntaxProvider,
        path: &ProjectPath,
        text: &str,
        held: &mut HeldTree,
    ) -> bool {
        analyzed_as(provider, path, &Fresh::of(provider, path, text), held)
    }

    /// The same for a text whose parse without a held tree is known.
    fn analyzed_as(
        provider: &dyn SyntaxProvider,
        path: &ProjectPath,
        fresh: &Fresh,
        held: &mut HeldTree,
    ) -> bool {
        let text = fresh.text.as_str();
        let mut parser = parser_of(provider);
        let edited = held
            .parsed
            .as_ref()
            .and_then(|parsed| parsed.reparse(&mut parser, text, SyntaxLimits::DEFAULT))
            .map(|(tree, _)| tree);
        if let Some(edited) = &edited {
            assert_eq!(
                edited.root_node().to_sexp(),
                fresh.structure,
                "{path:?}:\n{text}"
            );
        }
        assert_eq!(
            analyzed_held(provider, path, text, held),
            fresh.facts,
            "{path:?}:\n{text}"
        );
        edited.is_some()
    }

    /// The facts of `text` through `held`.
    fn analyzed_held(
        provider: &dyn SyntaxProvider,
        path: &ProjectPath,
        text: &str,
        held: &mut HeldTree,
    ) -> SyntaxDocument {
        let source = SyntaxSource {
            path,
            text,
            identity: None,
        };
        provider
            .analyze_held(source, SyntaxLimits::DEFAULT, held)
            .expect("facts")
    }

    /// Returns how many of the [`ROUNDS`] valid sources followed the walk before them, and how
    /// many sources broken after them did.
    fn random_edits_equal_fresh_parses(path: &str, declarations: &[&str]) -> (usize, usize) {
        random_edits_between(path, ["", ""], declarations)
    }

    /// The same for declarations between `open` and `close`.
    fn random_edits_between(
        path: &str,
        [open, close]: [&str; 2],
        declarations: &[&str],
    ) -> (usize, usize) {
        let path = ProjectPath::new(path).expect("a project path");
        let extension = path.as_ref().extension().and_then(|name| name.to_str());
        let provider = registry::provider_for_extension(extension.expect("an extension"))
            .expect("a shipped provider");
        let mut sequence = Sequence(88_172_645_463_325_252);
        let mut held = HeldTree::default();
        let mut file: Vec<&str> = declarations.repeat(3);
        let (mut reused, mut follows, mut broken_follows) = (0, 0, 0);
        let text = |file: &[&str]| format!("{open}{}{close}", file.concat());
        analyzed_as_fresh(provider, &path, &text(&file), &mut held);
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
            let valid = text(&file);
            reused += usize::from(analyzed_as_fresh(provider, &path, &valid, &mut held));
            follows += usize::from(held.followed);
            let mut broken = valid;
            for _ in 0..sequence.below(BROKEN_EDITS_MAX + 1) {
                let start = broken.floor_char_boundary(sequence.place(broken.len()));
                let end = broken.floor_char_boundary(start + sequence.below(12));
                broken.replace_range(start..end, BROKEN[sequence.below(BROKEN.len())]);
                analyzed_as_fresh(provider, &path, &broken, &mut held);
                broken_follows += usize::from(held.followed);
            }
        }
        assert_eq!(reused, ROUNDS, "every valid source follows a held tree");
        (follows, broken_follows)
    }

    /// Two classes repeat their names within the bound each and past it together: the text that
    /// adds the second is refused after the first as it is alone, and taking it out again
    /// answers as before.
    #[test]
    fn names_repeated_past_the_text_bound_refuse_an_edited_file_as_a_fresh_one() {
        let class = |letter: &str| {
            let name = letter.repeat(1 << 20);
            format!("class {name} {{ {} }}\n", "m() {} ".repeat(25))
        };
        let path = ProjectPath::new("classes.js").expect("a project path");
        let provider = registry::provider_for_extension("js").expect("a shipped provider");
        let first = class("a");
        let both = format!("{first}{}", class("b"));
        let mut held = HeldTree::default();
        analyzed_as_fresh(provider, &path, &first, &mut held);
        let source = SyntaxSource {
            path: &path,
            text: &both,
            identity: None,
        };
        let limits = SyntaxLimits::DEFAULT;
        for refused in [
            provider.analyze_held(source, limits, &mut held),
            provider.analyze(source, limits),
        ] {
            assert_eq!(
                refused.expect_err("names past the bound").slug(),
                rift_error::errors::syntax::facts_text_exceeded::SLUG
            );
        }
        analyzed_as_fresh(provider, &path, &first, &mut held);
    }

    /// Statements of a file with more of them than a walk has blocks.
    const STATEMENTS: usize = 700;
    /// The statements that are edited one after the other, each in the file as it was.
    const PLACES: [usize; 9] = [0, 1, 2, 299, 300, 301, 302, 303, STATEMENTS - 1];
    /// New statements the edits of one place write.
    const NEW_STATEMENTS: usize = 6;

    /// One of the tests the edits of a file with many statements are divided into, by positions
    /// in [`PLACES`]. The blocks of a held walk follow the edits before, so a part repeats the
    /// edits of the places right before its own, whose answers another part compares.
    struct Part {
        repeated: Range<usize>,
        compared: Range<usize>,
        /// Whether the edits of a broken text come after the places.
        errors: bool,
    }

    const START: Part = Part {
        repeated: 0..0,
        compared: 0..3,
        errors: false,
    };
    const MIDDLE: Part = Part {
        repeated: 0..0,
        compared: 3..6,
        errors: false,
    };
    const BEHIND_THE_MIDDLE: Part = Part {
        repeated: 3..6,
        compared: 6..8,
        errors: false,
    };
    const END: Part = Part {
        repeated: 0..0,
        compared: 8..9,
        errors: true,
    };

    /// The last place and the broken text behind the edits of every other place, as one chain. A
    /// block an earlier edit divided stays so while the edits far from it move its rows.
    const ONE_CHAIN: Part = Part {
        repeated: 0..8,
        compared: 8..9,
        errors: true,
    };

    /// Divides the edits of each file among tests: a module of its name with one for each part.
    macro_rules! in_parts {
        ($($name:ident: $edits:expr;)+) => {
            $(mod $name {
                #[test]
                fn start() {
                    $edits(&super::START);
                }

                #[test]
                fn middle() {
                    $edits(&super::MIDDLE);
                }

                #[test]
                fn behind_the_middle() {
                    $edits(&super::BEHIND_THE_MIDDLE);
                }

                #[test]
                fn end() {
                    $edits(&super::END);
                }
            })+
        };
    }

    in_parts! {
        edits_of_many_rust_items_follow: super::edits_of_rust_items_follow;
        edits_of_many_javascript_statements_follow: super::edits_of_javascript_statements_follow;
        edits_of_many_typescript_statements_follow: super::edits_of_typescript_statements_follow;
        edits_of_many_tsx_statements_follow: super::edits_of_tsx_statements_follow;
        edits_of_many_python_statements_follow: super::edits_of_python_statements_follow;
    }

    #[test]
    fn edits_of_many_rust_items_follow_in_one_chain() {
        edits_of_rust_items_follow(&ONE_CHAIN);
    }

    #[test]
    fn the_parts_compare_every_place_once() {
        let parts = [START, MIDDLE, BEHIND_THE_MIDDLE, END];
        assert_eq!(parts.iter().filter(|part| part.errors).count(), 1);
        let compared = parts.into_iter().flat_map(|part| part.compared);
        assert!(compared.eq(0..PLACES.len()));
    }

    /// Each edit of a file with more statements than blocks moves the rows it leaves unchanged:
    /// at the start, in the middle and at the end of the file, inside a statement and across
    /// its borders. So does the first text without an error after edits of a `broken` one.
    fn edits_of_many_statements_follow(
        part: &Part,
        path: &str,
        comment: &str,
        broken: &str,
        statement: fn(usize) -> String,
    ) {
        let path = ProjectPath::new(path).expect("a project path");
        let extension = path.as_ref().extension().and_then(|name| name.to_str());
        let provider = registry::provider_for_extension(extension.expect("an extension"))
            .expect("a shipped provider");
        let mut held = HeldTree::default();
        let mut file: Vec<String> = (0..STATEMENTS).map(statement).collect();
        let mut whole = Fresh::of(provider, &path, &file.concat());
        analyzed_as(provider, &path, &whole, &mut held);
        for index in part.repeated.clone().chain(part.compared.clone()) {
            let place = PLACES[index];
            let mut next = STATEMENTS + NEW_STATEMENTS * index;
            let mut edited = file.clone();
            for edit in 0..5 {
                next += 1;
                match edit {
                    0 => edited[place] = statement(next),
                    1 => edited.insert(place, statement(next)),
                    2 => drop(edited.remove(place)),
                    3 => edited[place].push_str(comment),
                    _ => {
                        let last = (place + 4).min(edited.len());
                        drop(edited.splice(place..last, [statement(next), statement(next + 1)]));
                    }
                }
                let text = edited.concat();
                if part.compared.contains(&index) {
                    analyzed_as_fresh(provider, &path, &text, &mut held);
                } else {
                    drop(analyzed_held(provider, &path, &text, &mut held));
                }
                assert!(held.followed, "edit {edit} of statement {place}");
            }
            analyzed_as(provider, &path, &whole, &mut held);
            assert!(held.followed, "all edits of statement {place} undone");
        }
        if !part.errors {
            return;
        }
        // The rows of the statements before, between and after two places stay.
        let mut next = STATEMENTS + NEW_STATEMENTS * PLACES.len();
        for [first, second] in [[10, 400], [400, 10], [STATEMENTS - 1, 0]] {
            file.insert(first, broken.to_owned());
            let with_error = Fresh::of(provider, &path, &file.concat());
            analyzed_as(provider, &path, &with_error, &mut held);
            analyzed_as(provider, &path, &whole, &mut held);
            assert!(
                held.followed,
                "the text before the error at {first} is back"
            );
            analyzed_as(provider, &path, &with_error, &mut held);
            next += 1;
            file.insert(second, statement(next));
            analyzed_as_fresh(provider, &path, &file.concat(), &mut held);
            file.retain(|statement| statement != broken);
            whole = Fresh::of(provider, &path, &file.concat());
            analyzed_as(provider, &path, &whole, &mut held);
            assert!(held.followed, "the error at {first} is gone");
        }
    }

    /// Puts each piece at every border of `file`, with a line end at the end of the text and
    /// without, and takes it out again. Every text starts with `mark`. The rows of the others
    /// are moved, unless the piece `decides` them.
    fn pieces_at_every_border_equal_fresh_parses(
        (path, mark): (&str, &str),
        file: &[&str],
        pieces: &[(&str, bool)],
    ) {
        let path = ProjectPath::new(path).expect("a project path");
        let extension = path.as_ref().extension().and_then(|name| name.to_str());
        let provider = registry::provider_for_extension(extension.expect("an extension"))
            .expect("a shipped provider");
        let whole = format!("{mark}{}", file.concat());
        let cut = Fresh::of(provider, &path, whole.trim_end_matches('\n'));
        let whole = Fresh::of(provider, &path, &whole);
        for (piece, decides) in pieces {
            let mut held = HeldTree::default();
            let mut follows = 0;
            analyzed_as(provider, &path, &whole, &mut held);
            for place in 0..=file.len() {
                let (before, after) = file.split_at(place);
                let text = format!("{mark}{}{piece}{}", before.concat(), after.concat());
                analyzed_as_fresh(provider, &path, &text, &mut held);
                analyzed_as(provider, &path, &whole, &mut held);
                follows += usize::from(held.followed);
                analyzed_as_fresh(provider, &path, text.trim_end_matches('\n'), &mut held);
                analyzed_as(provider, &path, &cut, &mut held);
                analyzed_as(provider, &path, &whole, &mut held);
            }
            assert!(
                *decides || follows > file.len() / 2,
                "{path:?}, {piece:?}: {follows} edits moved rows"
            );
        }
    }

    /// Each edit in one statement that fills its file moves the rows of the members it leaves
    /// unchanged. The same edits between other statements give the facts of a fresh parse.
    fn edits_of_many_members_follow(
        path: &str,
        [open, close]: [&str; 2],
        around: &str,
        member: fn(usize) -> String,
    ) {
        const MEMBERS: usize = 200;
        let path = ProjectPath::new(path).expect("a project path");
        let extension = path.as_ref().extension().and_then(|name| name.to_str());
        let provider = registry::provider_for_extension(extension.expect("an extension"))
            .expect("a shipped provider");
        for around in ["", around] {
            let text =
                |members: &[String]| format!("{around}{open}{}{close}{around}", members.concat());
            let mut held = HeldTree::default();
            let file: Vec<String> = (0..MEMBERS).map(member).collect();
            let whole = Fresh::of(provider, &path, &text(&file));
            analyzed_as(provider, &path, &whole, &mut held);
            for place in [0, 1, 99, 100, 101, 102, MEMBERS - 1] {
                let mut edited = file.clone();
                for edit in 0..5 {
                    let next = MEMBERS + 5 * place + edit;
                    match edit {
                        0 => edited[place] = member(next),
                        1 => edited.insert(place, member(next)),
                        2 => drop(edited.remove(place)),
                        3 => edited.truncate(place + 1),
                        _ => edited.push(member(next)),
                    }
                    analyzed_as_fresh(provider, &path, &text(&edited), &mut held);
                    // A file cut to its first members can have one block only.
                    let kept = edit < 3 || place > 50;
                    assert!(held.followed || !kept, "edit {edit} of member {place}");
                }
                analyzed_as(provider, &path, &whole, &mut held);
            }
            // The outer statement changes before its body, and a statement stands before it.
            for changed in [
                text(&file).replacen("Many", "Other", 1),
                format!("{around}\n{around}{}", text(&file)),
            ] {
                analyzed_as_fresh(provider, &path, &changed, &mut held);
                analyzed_as(provider, &path, &whole, &mut held);
            }
        }
    }

    #[test]
    fn edits_of_many_rust_members_follow() {
        let around = "/// Text é.\n#[derive(Debug)]\npub struct Around;\n\n";
        edits_of_many_members_follow(
            "src/many.rs",
            ["#[cfg(test)]\nmod Many {\n    use super::*;\n\n", "}\n"],
            around,
            |number| match number % 4 {
                0 => format!("    use module{number}::{{Name{number}, vec}};\n"),
                1 => format!("    /// Text é.\n    pub struct Item{number}(u8);\n\n"),
                2 => format!(
                    "    impl Area for Item{} {{\n        fn at(&self) -> u8 {{ self.0 }}\n    }}\n\n",
                    number - 1
                ),
                _ => format!(
                    "    #[test]\n    fn function{number}() {{\n        let left = {number};\n        call!(left);\n    }}\n\n"
                ),
            },
        );
        edits_of_many_members_follow(
            "src/many.rs",
            [
                "impl<T: Clone> Area<T> for Many<T> {\n    type Item = T;\n\n",
                "}\n",
            ],
            around,
            |number| match number % 2 {
                0 => format!("    const LIMIT{number}: u8 = {number};\n"),
                _ => format!(
                    "    /// Text é.\n    #[inline]\n    fn method{number}(&self, left: T) -> T {{\n        self.method1(left.clone())\n    }}\n\n"
                ),
            },
        );
    }

    #[test]
    fn edits_of_many_ecmascript_members_follow() {
        for (path, open) in [
            (
                "src/many.ts",
                "export abstract class Many<T> extends Base<T> {\n  first = 0;\n",
            ),
            (
                "src/many.js",
                "export class Many extends Base {\n  first = 0;\n",
            ),
        ] {
            edits_of_many_members_follow(path, [open, "}\n"], "function around() {}\n", |number| {
                match number % 3 {
                    0 => format!("  field{number} = `é${{{number}}}`;\n"),
                    1 => format!(
                        "  get value{number}() {{ return this.field{}; }}\n",
                        number - 1
                    ),
                    _ => format!(
                        "  /** @param {{Base}} left */\n  method{number}(left) {{\n    let other = left;\n    this.first = other;\n  }}\n\n"
                    ),
                }
            });
        }
        for (path, open) in [
            (
                "src/many.ts",
                "export namespace Many {\n  type First = string;\n",
            ),
            (
                "src/many.d.ts",
                "declare module \"Many\" {\n  export import First = Base;\n",
            ),
        ] {
            edits_of_many_members_follow(
                path,
                [open, "}\n"],
                "import type { Base } from \"base\";\n",
                |number| match number % 3 {
                    0 => format!("  export type Name{number} = Base | \"é{number}\";\n"),
                    1 => format!(
                        "  /** Text. */\n  export interface Item{number} {{\n    at: First;\n  }}\n\n"
                    ),
                    _ => format!(
                        "  function function{number}(left: First): Item{};\n",
                        number - 1
                    ),
                },
            );
        }
    }

    #[test]
    fn edits_of_many_python_members_follow() {
        edits_of_many_members_follow(
            "pkg/many.py",
            [
                "@final\nclass Many(Base):\n    \"\"\"Text é.\"\"\"\n\n    first: int = 0\n",
                "",
            ],
            "LIMIT = 1\n\n\n",
            |number| match number % 3 {
                0 => format!("    field{number}: int = {number}\n    \"\"\"Text {number}.\"\"\"\n"),
                1 => format!(
                    "    @property\n    def value{number}(self):\n        return self.field{}\n\n",
                    number - 1
                ),
                _ => format!(
                    "    def method{number}(self, left=None):\n        other = left\n        self.first = other\n        return Many.first\n\n"
                ),
            },
        );
    }

    /// Members that belong to the one after them, that change what others mean, or that the
    /// rest of the body decides about.
    #[test]
    fn random_edits_of_rust_members_equal_fresh_parses() {
        let (follows, _) = random_edits_between(
            "src/lib.rs",
            [
                "trait Far {}\n#[cfg(test)]\nmod tests {\n",
                "}\nimpl Far for u8 {}\n",
            ],
            &[
                "    //! Inner é.\n",
                "    #[cfg(unix)]\n",
                "    // A comment.\n",
                "    /// Documents.\n    fn calls(name: u8) { bind!(name); name; }\n\n",
                "    macro_rules! bind { ($name:ident) => { let $name = 1; } }\n",
                "    use super::{Far, vec};\n",
                "    pub trait Far { fn far(&self); }\n",
                "    impl Far for u16 {\n        fn far(&self) {}\n    }\n",
                "    #[macro_use]\n    mod deep;\n    mod inner { pub fn at() { println!(); } }\n",
            ],
        );
        assert!(follows > 0, "edits of a module move rows");
        random_edits_between(
            "src/lib.rs",
            ["impl<T> Point<T> {\n", "}\n"],
            &[
                "    #[inline]\n",
                "    /// Documents é.\n",
                "    fn at(&self) -> T { Self::new().at() }\n",
                "    pub const fn new() -> Self { let x = Self; x }\n\n",
                "    const LIMIT: usize = 1;\n",
            ],
        );
    }

    #[test]
    fn random_edits_of_ecmascript_members_equal_fresh_parses() {
        let module = [
            "  // A comment é.\n",
            "  /** Documents. */\n",
            "  const near = 1;\n",
            "  export function far(near: Shape): void;\n",
            "  export { near };\n",
            "  export default far;\n",
            "  interface Shape {\n    area(): number;\n  }\n",
            "  namespace Inner {\n    const near = 1;\n    export { near };\n  }\n",
        ];
        for (path, open) in [
            ("src/point.d.ts", "declare module \"point\" {\n"),
            ("src/point.ts", "namespace Point {\n"),
        ] {
            let around = "}\nexport class Last {}\n";
            let (follows, _) = random_edits_between(path, [open, around], &module);
            assert!(follows > 0, "{path}: edits of a module move rows");
        }
        for (path, member) in [
            (
                "src/point.ts",
                "  @decorated()\n  // A comment.\n  decorated() {}\n",
            ),
            ("src/point.ts", "  at(name: string): number;\n"),
            ("src/point.js", "  /** @type {Box} */\n"),
            ("src/point.js", "  late\n"),
        ] {
            random_edits_between(
                path,
                [
                    "class Point extends Base {\n",
                    "}\nmodule.exports = { Point };\n",
                ],
                &[
                    member,
                    "  // A comment é.\n",
                    "  /** @param {Box} size */\n",
                    "  field = (size) => size;\n",
                    "  static #count = 1;\n",
                    "  constructor(size) {\n    super();\n    this.size = size;\n  }\n\n",
                    "  method(size) {\n    exports.size = this.size;\n    return new Point(size);\n  }\n",
                    "  static {\n    this.#count = 2;\n  }\n",
                ],
            );
        }
    }

    #[test]
    fn random_edits_of_python_members_equal_fresh_parses() {
        for class in ["class Point(Base):\n", "@dataclass\nclass Point:\n"] {
            let (follows, _) = random_edits_between(
                "pkg/point.py",
                [
                    &format!("from typing import TYPE_CHECKING, overload\n\n{class}"),
                    "\nLIMIT = Point.x\n",
                ],
                &[
                    "    \"\"\"Documents é.\"\"\"\n",
                    "    x: int = 0\n",
                    "    if not isinstance(x, int):\n        raise TypeError\n",
                    "    assert isinstance(x, int)\n",
                    "    # A comment.\n",
                    "    del x\n",
                    "    @overload\n    def at(self, left: int) -> int: ...\n",
                    "    def at(self, left):\n        self.x = left\n        return [x for x in left]\n\n",
                    "    if TYPE_CHECKING:\n        def at(self, left: str) -> str: ...\n",
                    "    overload = None\n",
                    "    @property\n    def y(self):\n        global LIMIT\n        return self.x\n\n",
                    "    class Inner:\n        x = 1\n        def at(self): return x\n",
                ],
            );
            assert!(follows > 0, "{class:?}: edits of a class move rows");
        }
    }

    /// The file begins with its first statement or comment, so its scope moves with the spaces
    /// before them.
    #[test]
    fn spaces_before_the_first_statement_move_rows() {
        for (path, statements) in [
            (
                "src/lib.rs",
                ["use std::fmt;\n", "pub fn at() {}\n", "fn far() { at() }\n"],
            ),
            (
                "src/point.ts",
                [
                    "import { far } from \"far\";\n",
                    "let near = 1;\n",
                    "function at() { return far(near) }\n",
                ],
            ),
            (
                "src/point.js",
                [
                    "const far = require(\"far\");\n",
                    "let near = 1;\n",
                    "exports.at = function () { return far(near); };\n",
                ],
            ),
            (
                "pkg/point.py",
                [
                    "import far\n",
                    "near = 1\n",
                    "def at():\n    return far(near)\n",
                ],
            ),
        ] {
            let extension = path.rsplit('.').next().expect("an extension");
            let path = ProjectPath::new(path).expect("a project path");
            let provider = registry::provider_for_extension(extension).expect("a provider");
            let comment = if extension == "py" { "#" } else { "//" };
            let mut held = HeldTree::default();
            let text = statements.concat();
            analyzed_as_fresh(provider, &path, &text, &mut held);
            for before in [
                "\n",
                "\n\n\n",
                "",
                "\u{feff}",
                "\u{feff}\n",
                &format!("{comment} Licence é.\n"),
                &format!("\n{comment} Licence é.\n"),
                &format!("\n\n{}", statements[1]),
                "",
            ] {
                let text = format!("{before}{text}");
                analyzed_as_fresh(provider, &path, &text, &mut held);
                assert!(held.followed, "{path:?}: {before:?} before the file");
            }
        }
    }

    #[test]
    fn random_edits_of_rust_equal_fresh_parses() {
        let (follows, broken) = random_edits_equal_fresh_parses(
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
        assert!(follows > ROUNDS / 2, "{follows} edits moved rows");
        assert!(broken > 0, "sources with an error moved rows too");
    }

    fn edits_of_rust_items_follow(part: &Part) {
        edits_of_many_statements_follow(part, "src/many.rs", "// é\n", "fn open() {\n", |number| {
            match number % 4 {
                0 => format!("use module{number}::{{Name{number}, vec}};\n"),
                1 => format!(
                    "/// Text é.\n#[derive(Debug)]\npub struct Item{number} {{\n    field: u8,\n}}\n\n"
                ),
                2 => format!(
                    "impl Area for Item{} {{\n    fn method(&self, value: u8) -> u8 {{\n        let other = value + self.field;\n        other\n    }}\n}}\n\n",
                    number - 1
                ),
                _ => format!(
                    "#[cfg(unix)]\npub fn function{number}(left: u8) -> u8 {{\n    call!(left);\n    left\n}}\n\n"
                ),
            }
        });
    }

    /// Pieces that belong to the item after them, wherever it stands, that change what macros
    /// and impls elsewhere mean, or whose text the walk reads apart from its tree.
    #[test]
    fn rust_pieces_at_every_border_equal_fresh_parses() {
        let file = [
            "#![allow(dead_code)]\n",
            "use std::fmt;\n",
            "#[cfg(test)]\n#[path = \"x.rs\"]\n\n// A note.\n\nmod outside;\n",
            "pub trait Area {\n    fn area(&self) -> f64;\n}\n",
            "// A note.\nmacro_rules! keep {\n    ($value:ident) => { $value };\n}\n",
            "fn read(value: u8, other: u8) -> u8 {\n    keep!(value);\n    value + other\n}\n",
            "#[derive(Debug, Clone)]\npub struct Dot {\n    size: f64,\n}\n",
            "impl Area for Dot {\n    fn area(&self) -> f64 { self.size }\n}\n",
            "#[global_allocator]\nstatic HEAP: Dot = Dot { size: 1.0 };\n",
        ];
        // Each with whether other items read it, or it leaves no rows.
        let pieces = [
            ("#[cfg(unix)]\n", false),
            ("#[macro_use]\n\n", false),
            ("#![cfg(unix)]\n", false),
            ("// A note.\n\n", false),
            ("/// Documents é.\n", false),
            ("mod inside;\n", false),
            ("use other::vec::*;\n", false),
            ("use other::{derive, a::{b, c::{self, d}}};\n", false),
            ("#[macro_use]\nextern crate other;\n", false),
            ("macro_rules! derive {\n    () => {};\n}\n", false),
            (
                "macro_rules! keep {\n    ($value:ident) => { let $value = other; };\n}\n",
                true,
            ),
            ("trait Extra {\n    fn extra(&self);\n}\n", false),
            ("trait Area {}\n", true),
            (
                "impl Area for u8 {\n    fn area(&self) -> f64 { 1.0 }\n}\n",
                false,
            ),
            (
                "const impl Area for u16 {\n    fn area(&self) -> f64 { 1.0 }\n}\n",
                true,
            ),
            ("trait Bound: where u8: Copy {}\n", true),
            (
                "mod tests {\n    use super::*;\n    macro_rules! test { () => {}; }\n}\n",
                false,
            ),
            ("struct Open {\n", false),
            ("}\n", false),
        ];
        for mark in ["", "\u{feff}"] {
            pieces_at_every_border_equal_fresh_parses(("src/lib.rs", mark), &file, &pieces);
        }
    }

    #[test]
    fn the_items_of_an_impl_follow_the_visibility_of_its_trait() {
        let path = ProjectPath::new("src/lib.rs").expect("a project path");
        let provider = registry::provider_for_extension("rs").expect("the Rust provider");
        let text = |first: &str| {
            format!(
                "{first}\nstruct Dot;\n\nfn end() {{}}\n\nimpl Area for Dot {{\n    fn area(&self) {{}}\n}}\n"
            )
        };
        let mut held = HeldTree::default();
        for (first, follows) in [
            ("trait Area { fn area(&self); }", false),
            ("trait Area { fn area(&self); fn more(&self) {} }", true),
            ("trait Area { fn area(&self); }\ntrait Other {}", true),
            ("pub trait Area { fn area(&self); }\ntrait Other {}", false),
            ("pub trait Area { fn area(&self); }", true),
            ("", false),
        ] {
            analyzed_as_fresh(provider, &path, &text(first), &mut held);
            assert_eq!(held.followed, follows, "{first}");
        }
    }

    /// The keywords the parser never sees are blank in the text it reads.
    #[test]
    fn an_edit_of_blanked_keywords_equals_a_fresh_parse() {
        let path = ProjectPath::new("src/lib.rs").expect("a project path");
        let provider = registry::provider_for_extension("rs").expect("the Rust provider");
        let mut held = HeldTree::default();
        for bound in [
            "[const] Area",
            "~const  Area",
            "        Area",
            "[const] Area",
        ] {
            let text =
                format!("struct Dot;\n\nfn read<T: {bound}>(value: T) {{}}\n\nfn end() {{}}\n");
            analyzed_as_fresh(provider, &path, &text, &mut held);
        }
    }

    /// Imports are charged for each level of their groups, over the whole file.
    #[test]
    fn a_followed_walk_refuses_the_imports_a_fresh_one_refuses() {
        let path = ProjectPath::new("src/lib.rs").expect("a project path");
        let provider = registry::provider_for_extension("rs").expect("the Rust provider");
        let import = "use a::{b::{c::{d::{e::{f, g, h, i, j}}}}};\n";
        let texts = [
            format!("{import}\nfn one() {{}}\n"),
            format!("{import}\nfn one() {{}}\n\n{import}"),
            format!("{import}\nfn two() {{}}\n\n{import}"),
            format!("{import}{import}\nfn two() {{}}\n\n{import}"),
        ];
        let mut refused = 0;
        for elements_max in 1..200 {
            let limits = SyntaxLimits::new(1 << 10, elements_max, 64).expect("bounds");
            let mut held = HeldTree::default();
            for text in &texts {
                let source = SyntaxSource {
                    path: &path,
                    text,
                    identity: None,
                };
                let fresh = provider.analyze(source, limits).ok();
                refused += usize::from(fresh.is_none());
                assert_eq!(
                    provider.analyze_held(source, limits, &mut held).ok(),
                    fresh,
                    "{elements_max} elements:\n{text}"
                );
            }
        }
        assert!(refused > 0, "small bounds refuse the text");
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
        let (follows, broken) = random_edits_equal_fresh_parses("src/point.ts", &declarations);
        assert!(follows > ROUNDS / 2, "{follows} edits moved rows");
        assert!(broken > 0, "sources with an error moved rows too");
        random_edits_equal_fresh_parses("src/point.d.ts", &declarations);
        let windows = declarations.map(|text| text.replace('\n', "\r\n"));
        let windows = windows.each_ref().map(String::as_str);
        random_edits_equal_fresh_parses("src/point.ts", &windows);
    }

    /// Members that assignments write, among assignments that write none.
    #[test]
    fn random_edits_of_typescript_members_equal_fresh_parses() {
        let names = [
            "let count = 0;\ncount = 1;\ncount += 2;\n",
            "[count] = [3];\nfor (count of [4]) {}\n",
            "const rows: number[] = [];\nrows[0] = 5;\n",
            "export function read(value: number): number {\n  return value;\n}\n",
        ];
        let members = [
            "export class Shape {\n  constructor(size: number) {\n    this.size = size;\n    this.area = () => size;\n  }\n}\n",
            "function Box(this: any, size: number) {\n  this.size = size;\n}\n",
            "Box.open = Box.unfold = function unfold(step: number) { return step; };\n",
            "Box.prototype.grow = function grow() { return this.size; };\n",
            "({ size: Box.size } = { size: 6 });\n",
        ];
        for path in ["src/box.ts", "src/box.tsx"] {
            let (follows, _) = random_edits_equal_fresh_parses(path, &names);
            assert!(follows > 0, "{path}: edits of names move rows");
            let (follows, broken) =
                random_edits_equal_fresh_parses(path, &[names.as_slice(), &members].concat());
            assert!(follows > 0, "{path}: edits of members move rows");
            assert!(broken > 0, "{path}: sources with an error move rows too");
        }
    }

    /// Exports, members and documentation that another statement of the file decides.
    #[test]
    fn random_edits_of_javascript_equal_fresh_parses() {
        let (follows, broken) = random_edits_equal_fresh_parses(
            "src/index.js",
            &[
                "/** @param {Box} size */\nfunction Box(size) {\n  this.size = size;\n}\n\n",
                "Box.prototype.grow = function grow(step) {\n  return this.size + step;\n};\n",
                "Box.empty = Box.none = function () { return new Box(0); };\n",
                "const area = require(\"./area\"), { limit, ...rest } = require(\"./é\");\n",
                "exports.area = area;\n",
                "exports.limit = 10;\n",
                "exports.read = function (value) { return value; };\n",
                "module.exports = { area, Box, read() {} };\n",
                "var app = exports = module.exports = {};\napp.use = function use(path) {};\n",
                "Object.defineProperty(exports, \"late\", { enumerable: true, get: function () { return area; } });\n",
                "class Shape extends Box {\n  static count = 0;\n  read() { this.kept = new Box(1); return function inner() {}; }\n}\n",
                "/** @type {Shape} */\nlet shape = 1\n",
                "(function () {\n  if (area) return;\n  shape = area;\n})();\n",
                "if (!area) return;\n",
                "import other from \"./other.js\";\n",
                "export { area as size };\n",
                "await shape;\n",
                "const view = <Shape kind=\"a\">{area} text</Shape>;\n",
            ],
        );
        assert!(follows > 0, "edits moved rows");
        assert!(broken > 0, "sources with an error moved rows too");
    }

    fn edits_of_javascript_statements_follow(part: &Part) {
        edits_of_many_statements_follow(
            part,
            "src/many.js",
            "// é\n",
            "limit = (1 +;\n",
            |number| match number % 5 {
                0 => format!("const module{number} = require(\"./module{number}\");\n"),
                1 => format!(
                    "/** @param {{Item}} value */\nfunction Item{number}(value) {{\n  this.value = value;\n}}\n\n"
                ),
                2 => format!(
                    "Item{}.prototype.read = function read(step) {{\n  return this.value + step;\n}};\n",
                    number - 1
                ),
                3 => format!("exports.name{number} = function (value) {{ return value; }};\n"),
                _ => format!(
                    "class Class{number} extends Base {{\n  field = 1;\n  read() {{ this.kept = new Base(); return this.field; }}\n}}\n\n"
                ),
            },
        );
    }

    fn edits_of_typescript_statements_follow(part: &Part) {
        edits_of_typed_statements_follow(part, "src/many.ts");
    }

    fn edits_of_tsx_statements_follow(part: &Part) {
        edits_of_typed_statements_follow(part, "src/many.tsx");
    }

    fn edits_of_typed_statements_follow(part: &Part, path: &str) {
        edits_of_many_statements_follow(part, path, "// é\n", "const open = (1 +;\n", |number| {
            match number % 5 {
                0 => format!("import {{ type Name{number} }} from \"./module{number}\";\n"),
                1 => format!(
                    "/** Text é. */\nexport function read{number}<T>(value: T): T;\nexport function read{number}(value: unknown) {{\n  return value;\n}}\n\n"
                ),
                2 => format!(
                    "export class Class{number}<T> extends Base {{\n  constructor(private size: T) {{ super(); this.extra = 1; }}\n  area = (step: number) => step;\n}}\n\n"
                ),
                3 => {
                    format!("interface Shape {{\n  side{number}(value: string): number;\n}}\n")
                }
                _ => format!(
                    "namespace Inner{number} {{\n  function hidden() {{}}\n  export {{ hidden }};\n}}\n"
                ),
            }
        });
    }

    /// Pieces that continue the statement before them, describe the one after them, or change
    /// what the file exports and how it runs.
    #[test]
    fn javascript_pieces_at_every_border_equal_fresh_parses() {
        let file = [
            "'use strict';\n",
            "const { first, second: renamed } = require('./leaf');\n",
            "/** @param {Shape} shape */\nfunction area(shape) {\n  return shape.size;\n}\n",
            "function Box(size) {\n  this.size = size;\n}\n",
            "Box.prototype.grow = function grow(step) {\n  return this.size + step;\n};\n",
            "let limit = 1\n",
            "class Shape extends Box {\n  static count = 0;\n  read() { this.kept = new Box(1); return function inner() {}; }\n}\n",
            // What this establishes holds up to the end of the file.
            "if (!(limit instanceof Box)) throw limit;\n",
            "exports.area = area;\n",
            "exports.limit = 10;\n",
            "exports.read = function (value) { return value; };\n",
            "(function () {\n  if (limit) return;\n  limit = 2;\n})();\n",
            // Without a line end after it nothing follows this one.
            "if (!(limit instanceof Box)) throw limit;\n",
        ];
        // Each with whether it can decide the rows of another statement.
        let pieces = [
            ("/** @type {Shape} */\n", false),
            ("// A note.\n", false),
            ("/** @param {Box} size */ let late\n", false),
            ("/** @param {Box} size */ let late // x\u{2028};\n", false),
            ("/** @template T */\n\n", false),
            ("(late)\n", false),
            ("[limit].length\n", false),
            ("`text`\n", false),
            ("++\n", false),
            ("return;\n", false),
            ("await limit;\n", false),
            (
                "function late(size) { return function inner() {}; }\n",
                false,
            ),
            ("function Box() {}\n", true),
            ("Box.prototype = {};\n", false),
            ("limit = 3;\n", false),
            ("let require;\n", true),
            ("exports.late = function (value) {};\n", false),
            ("exports.limit = area;\n", true),
            ("module.exports = { area, read() {} };\n", true),
            (
                "module.exports = limit ? require('./a') : require('./b');\n",
                true,
            ),
            ("exports = module.exports = area;\n", true),
            (
                "var app = module.exports = { open() {} };\napp.late = function () {};\n",
                true,
            ),
            ("module[limit] = 1;\n", true),
            (
                "Object.defineProperty(exports, 'late', { get: function () { return area; } });\n",
                true,
            ),
            ("import other from './other.js';\n", true),
            ("export {};\n", true),
            ("export { limit };\n", true),
            ("function open() {\n", false),
            ("class Open {\n  read( {\n", false),
            ("}\n", false),
        ];
        for mark in ["", "\u{feff}"] {
            pieces_at_every_border_equal_fresh_parses(("src/index.js", mark), &file, &pieces);
        }
    }

    #[test]
    fn typescript_pieces_at_every_border_equal_fresh_parses() {
        let file = [
            "import { type Base } from './base';\n",
            "/** Doc é. */\nexport function read(value: string): string;\n",
            "export function read(value: unknown) { return value as string; }\n",
            "interface Point { x: number }\n",
            "interface Point { y: number }\n",
            "namespace Inner { export const value = 1; function hidden() {} export { hidden }; }\n",
            "@sealed\nexport class Shape<T> extends Base {\n  constructor(private size: T) { super(); this.extra = 1; }\n  area = (step: number) => step;\n}\n",
            "const limit = 1\n",
            "enum Kind { A = 1, B }\n",
            "type Names = keyof Point;\n",
        ];
        let pieces = [
            ("/** Doc. */\n", false),
            ("// A note.\n", false),
            ("(limit)\n", false),
            ("@late\n", false),
            ("export function read(value: number): number;\n", false),
            ("function Inner() {}\n", false),
            (
                "declare module 'other' { export const x: number; }\n",
                false,
            ),
            (
                "declare global { interface Window { late: string } }\n",
                false,
            ),
            ("export {};\n", false),
            ("export { far };\n", false),
            ("export { limit };\n", true),
            ("export default limit;\n", true),
            ("export = read;\n", true),
            ("export { type, as } from './words';\n", false),
            ("class Open {\n  read() {\n", false),
            ("}\n", false),
        ];
        pieces_at_every_border_equal_fresh_parses(("src/index.ts", ""), &file, &pieces);

        let declarations = [
            "export declare function read(value: string): string;\n",
            "interface Point { x: number }\n",
            "declare const limit: number;\n",
            "declare namespace Inner { const value: number; }\n",
            "type Later = import('./later').Later;\n",
        ];
        let pieces = [
            ("declare class Late { read(value: number): void }\n", false),
            ("export declare const late: number;\n", false),
            ("export {};\n", true),
            ("export { limit };\n", true),
            ("export = limit;\n", true),
            ("declare function open(\n", false),
        ];
        pieces_at_every_border_equal_fresh_parses(("src/index.d.ts", ""), &declarations, &pieces);
    }

    /// A tag that opens or closes an element takes the statements after it into its text.
    #[test]
    fn elements_at_every_border_equal_fresh_parses() {
        let file = [
            "import { Row } from './row';\n",
            "export const View = (props) => <ul>{props.items.map(item => <li key={item}>text</li>)}</ul>;\n",
            "function Panel() {\n  return (\n    <Row>\n      <b>é</b>\n    </Row>\n  );\n}\n",
            "const less = 1 < 2;\n",
        ];
        let pieces = [
            ("<b>\n", false),
            ("</b>\n", false),
            ("const open = <b>\n", false),
            ("const text = <b>{/** @type {Row} */ less}</b>;\n", false),
        ];
        for path in ["src/view.jsx", "src/view.tsx"] {
            pieces_at_every_border_equal_fresh_parses((path, ""), &file, &pieces);
        }
    }

    /// An export moves the rows of the statements that do not hold the name it exports.
    #[test]
    fn a_new_export_follows_unless_another_statement_declares_it() {
        let path = ProjectPath::new("src/index.js").expect("a project path");
        let provider = registry::provider_for_extension("js").expect("the JavaScript provider");
        let mut held = HeldTree::default();
        for (exports, follows) in [
            ("exports.one = function () {};", false),
            (
                "exports.one = function () {};\nexports.two = function () {};",
                true,
            ),
            ("exports.one = far;", true),
            ("exports.one = area;", false),
            ("exports.one = 1;", false),
            ("", true),
            ("import \"./other.js\";", true),
        ] {
            let text = format!("'use strict';\n{exports}\nlet limit = 1;\nfunction area() {{}}\n");
            analyzed_as_fresh(provider, &path, &text, &mut held);
            assert_eq!(held.followed, follows, "{exports}");
        }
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
        let (follows, broken) = random_edits_equal_fresh_parses("pkg/point.py", &declarations);
        assert!(follows > ROUNDS / 2, "{follows} edits moved rows");
        assert!(broken > 0, "sources with an error moved rows too");
        // The scanner measures the indentation after either line end.
        let windows = declarations.map(|text| text.replace('\n', "\r\n"));
        let windows = windows.each_ref().map(String::as_str);
        let (follows, _) = random_edits_equal_fresh_parses("pkg/point.py", &windows);
        assert!(
            follows > ROUNDS / 2,
            "{follows} edits of CRLF text moved rows"
        );
    }

    fn edits_of_python_statements_follow(part: &Part) {
        edits_of_many_statements_follow(part, "pkg/many.py", "# é\n", "limit = (1 +\n", |number| {
            match number % 4 {
                0 => format!("import module{number} as name{number}\n"),
                1 => format!("LIMIT{number} = name{}\n\"\"\"Text é.\"\"\"\n", number - 1),
                2 => format!(
                    "class Class{number}(Base):\n    field: int = 0\n\n    def method(self, value=None):\n        self.kept = [item for item in value]\n        return self.kept\n\n\n"
                ),
                _ => format!(
                    "def function{number}(left, *rest):\n    total = left\n    del left\n    return total, rest\n\n\n"
                ),
            }
        });
    }

    /// Names that another statement of the file binds, hides, deletes or documents, and
    /// overloads, which depend on the import of their decorator.
    #[test]
    fn random_edits_of_python_names_equal_fresh_parses() {
        for path in ["pkg/names.py", "pkg/names.pyi"] {
            let (follows, _) = random_edits_equal_fresh_parses(
                path,
                &[
                    "from typing import TYPE_CHECKING, overload\n",
                    "import typing as t\n",
                    "from os.path import *\n",
                    "from .shape import Shape as Shape\n",
                    "overload = None\n",
                    "@overload\ndef area(shape: int) -> int: ...\n",
                    "@t.overload\ndef area(shape: str) -> str: ...\n",
                    "def area(shape): return shape\n",
                    "if TYPE_CHECKING:\n    def hidden(shape: int) -> int: ...\n",
                    "shape = 1\n\"\"\"The shape é.\"\"\"\n",
                    "area.__doc__ = \"Measures é.\"\n",
                    "del shape\n",
                    "shape += 1; total = [shape for shape in range(shape)]\n",
                    "__all__ = [\"area\", \"shape\"]\n",
                    "__all__ += [\"grow\"]\n",
                    "def grow(step=shape, *names):\n    global shape\n    total = step\n    def inner():\n        return total, names\n    shape = total\n    del total\n    return inner\n",
                    "class Box(Shape):\n    size = shape\n    def fill(self, amount: int):\n        self.amount = amount\n        if amount is not None:\n            return self.amount\n",
                    "type Pair[T] = tuple[T, shape]\n",
                    "items = []\nitems.append(Box())\n",
                    "match shape:\n    case Box(size=size) as box:\n        pass\n",
                    "with open(shape) as shape, area(1) as other:\n    lambda shape: other\n",
                ],
            );
            assert!(follows > ROUNDS / 3, "{path}: {follows} edits moved rows");
        }
    }

    /// Pieces that join, swallow or break the statements beside them, or change what the
    /// others mean, at every border of a file: with a line end at its end and without, and
    /// with a byte order mark in every text.
    #[test]
    fn python_pieces_at_every_border_equal_fresh_parses() {
        let file = [
            "import typing as t\n",
            "from typing import TYPE_CHECKING, overload\n",
            "shape = 1\n",
            "\"\"\"The shape é.\"\"\"\n",
            // What these establish holds up to the end of the file.
            "if not isinstance(shape, int):\n    raise TypeError\n",
            "assert isinstance(shape, int)\n",
            "if TYPE_CHECKING:\n    def hidden(shape: int) -> int: ...\n",
            "class Box:\n    @staticmethod\n    def size(amount: int): return amount\n",
            "@overload\ndef area(shape: int) -> int: ...\n",
            "@overload\ndef area(shape: str) -> str: ...\n",
            "def area(shape): return shape\n",
            "__all__ = [\"area\"]\n",
            "def grow(step):\n    \"\"\"Grows.\"\"\"\n    return step\n",
            // Without a line end after it nothing follows this one.
            "if not isinstance(shape, int):\n    raise TypeError\n",
        ];
        // Each with whether it decides the overload states of the whole file.
        let pieces = [
            ("    late = 1\n", false),
            ("else:\n    pass\n", false),
            ("    # A note.\n", false),
            ("\"\"\"\n", false),
            ("@overload\n", false),
            ("@staticmethod\n\n", false),
            ("@overload\ndef area(shape: bytes) -> bytes: ...\n", false),
            ("def area(shape): return shape\n", false),
            ("import os, sys\n", false),
            ("__all__ += [\"grow\"]\n", false),
            (
                "if not isinstance(shape, int):\n    raise TypeError\n",
                false,
            ),
            ("type Pack[*Ts = *int] = int\n", false),
            (
                "def outer():\n    count = 0\n    def inner():\n        nonlocal count\n        count += 1\n",
                false,
            ),
            ("size = shape  # A note.\n", false),
            ("total = shape + \\\n    1\n", false),
            ("staticmethod = None\n", true),
            ("t.TYPE_CHECKING = True\n", true),
        ];
        for (path, mark) in [
            ("pkg/shape.py", ""),
            ("pkg/shape.pyi", ""),
            ("pkg/shape.py", "\u{feff}"),
        ] {
            pieces_at_every_border_equal_fresh_parses((path, mark), &file, &pieces);
        }
    }

    #[test]
    fn an_overload_follows_the_import_of_its_decorator() {
        let path = ProjectPath::new("pkg/shape.py").expect("a project path");
        let provider = registry::provider_for_extension("py").expect("the Python provider");
        let source = |import: &str, value: &str| {
            format!(
                "import os\n\n{import}\nlimit = {value}\n\n@overload\ndef area(shape: int) -> int: ...\n@overload\ndef area(shape: str) -> str: ...\ndef area(shape): return shape\n"
            )
        };
        let import = "from typing import overload\n";
        let mut held = HeldTree::default();
        analyzed_as_fresh(provider, &path, &source(import, "1"), &mut held);
        analyzed_as_fresh(provider, &path, &source(import, "[1, 2]"), &mut held);
        assert!(
            held.followed,
            "an edit beside the import moves the overloads"
        );
        for changed in [
            "",
            import,
            "from typing import Any, overload\n",
            "from shapes import overload\n",
            "from typing import overload\noverload = None\n",
        ] {
            analyzed_as_fresh(provider, &path, &source(changed, "[1, 2]"), &mut held);
        }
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
