//! Names as a source text spells them, found without parsing it.

use crate::{RustKeyword, RustStdName};

/// What Rust writes before a name that is also a keyword.
const RAW: &str = "r#";

/// How many times its own length [`rust_renames`] reads of a source at most. The items of a
/// source follow each other, so one is read about once. It is read more often only where the
/// word `use` stands again and again within what looks like one item.
const READS_MAX: usize = 4;

/// Whether `letter` can be part of a name.
pub(crate) fn in_word(letter: char) -> bool {
    letter.is_alphanumeric() || matches!(letter, '_' | '$')
}

/// `name` without the mark of a raw Rust name.
#[must_use]
pub fn plain_name(name: &str) -> &str {
    name.strip_prefix(RAW).unwrap_or(name)
}

/// The name `text` starts with, empty where it starts with none.
#[must_use]
pub fn leading_name(text: &str) -> &str {
    let text = plain_name(text);
    let end = text.find(|letter: char| !in_word(letter));
    &text[..end.unwrap_or(text.len())]
}

/// The names in `text`, in source order.
pub fn names_in(text: &str) -> impl Iterator<Item = &str> {
    placed_names(text).map(|(_, name)| name)
}

/// The names in `text` and the offset of each, in source order.
pub fn placed_names(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut following = 0;
    text.split_inclusive(|letter: char| !in_word(letter))
        .map(move |part| {
            let at = following;
            following += part.len();
            (at, part.trim_end_matches(|letter: char| !in_word(letter)))
        })
        .filter(|(_, name)| !name.is_empty())
}

/// The offset of each place where `source` writes `name` as a whole word, in source order.
pub fn name_places<'text>(
    source: &'text str,
    name: &'text str,
) -> impl Iterator<Item = usize> + 'text {
    source
        .match_indices(name)
        .map(|(at, _)| at)
        .filter(move |at| {
            !name.is_empty()
                && !source[..*at].ends_with(in_word)
                && !source[*at + name.len()..].starts_with(in_word)
        })
}

/// The names and the single other characters of Rust `text`, without blanks and comments.
#[must_use]
pub const fn rust_words(text: &str) -> RustWords<'_> {
    RustWords { rest: text }
}

/// The words [`rust_words`] reads.
#[derive(Clone, Debug)]
pub struct RustWords<'text> {
    /// What is not read yet.
    rest: &'text str,
}

impl<'text> Iterator for RustWords<'text> {
    type Item = &'text str;

    fn next(&mut self) -> Option<&'text str> {
        loop {
            self.rest = self.rest.trim_start();
            let comment_end = if self.rest.starts_with("//") {
                "\n"
            } else if self.rest.starts_with("/*") {
                "*/"
            } else {
                break;
            };
            let comment = self.rest.split_once(comment_end);
            self.rest = comment.map_or("", |(_, following)| following);
        }
        let name = leading_name(self.rest);
        let word = if name.is_empty() {
            &self.rest[..self.rest.chars().next()?.len_utf8()]
        } else {
            name
        };
        let raw = if name.is_empty() || !self.rest.starts_with(RAW) {
            0
        } else {
            RAW.len()
        };
        self.rest = &self.rest[raw + word.len()..];
        Some(word)
    }
}

/// Whether `word` of Rust is a name, also one a macro fills in.
fn is_name(word: &str) -> bool {
    word != "$" && word.starts_with(in_word)
}

/// A name that a Rust `use` gives to what has another name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RustRename<'text> {
    /// The name before.
    pub from: &'text str,
    /// The name after.
    pub to: &'text str,
}

/// Each `X as Y` in the `use` items of `source`, or `None` where that takes more than
/// [`READS_MAX`] reads of `source`: any type can then have another name.
///
/// Read from the text alone, so what only looks like an item counts too: there can be a
/// rename too many. One whose names a macro fills in is left out.
#[must_use]
pub fn rust_renames(source: &str) -> Option<Vec<RustRename<'_>>> {
    let word = RustKeyword::Use.as_str();
    let mut left = source.len().saturating_mul(READS_MAX);
    let mut renames = Vec::new();
    for at in name_places(source, word) {
        let read = add_renames(&source[at + word.len()..], &mut renames);
        left = left.checked_sub(read)?;
    }
    Some(renames)
}

/// Adds the renames of the one `use` item whose path `text` starts with, and tells how many
/// bytes it read.
fn add_renames<'text>(text: &'text str, renames: &mut Vec<RustRename<'text>>) -> usize {
    let is_told = |word: &str| is_name(word) && !word.starts_with('$');
    // The name that stands before each open bracket.
    let mut groups = Vec::new();
    let (mut path, mut before, mut old) = ("", "", "");
    let mut words = rust_words(text);
    for word in words.by_ref() {
        if RustKeyword::As.matches(before) {
            if is_told(old) && is_told(word) && !RustKeyword::Placeholder.matches(word) {
                let (from, to) = (old, word);
                renames.push(RustRename { from, to });
            }
        } else if RustKeyword::As.matches(word) {
            old = if RustKeyword::SelfValue.matches(before) {
                groups.last().copied().unwrap_or(before)
            } else {
                before
            };
        } else if is_name(word) && is_name(before) {
            // Two names without a sign between them are no path.
            break;
        }
        match word {
            "{" | "(" | "[" => groups.push(path),
            "}" | ")" | "]" => {
                if groups.pop().is_none() {
                    break;
                }
            }
            ";" => break,
            _ if is_name(word) => path = word,
            _ => {}
        }
        before = word;
    }
    text.len() - words.rest.len()
}

/// The macros Rust `text` calls, in source order: the name of each, or `None` where its path
/// leads to another crate or a macro fills it in, as one name or as a repetition.
#[must_use]
pub fn rust_macro_calls(text: &str) -> Vec<Option<&str>> {
    let mut calls = Vec::new();
    // The first and the last name of the path that is read, and the three words before.
    let (mut root, mut name) = ("", "");
    let (mut earliest, mut earlier, mut before) = ("", "", "");
    for word in rust_words(text) {
        let is_call = before == "!" && matches!(word, "(" | "[" | "{");
        if is_call && is_name(earlier) && !can_precede_negation(name) {
            let is_near = root == name || is_near_root(root);
            calls.push((is_near && !name.starts_with('$')).then_some(name));
        } else if is_call && matches!(earlier, "+" | "*" | "?") {
            // The path is a repetition. A sum with a negated value counts too.
            calls.push(None);
        }
        if is_name(word) {
            if !is_name(earliest) || (earlier, before) != (":", ":") {
                root = word;
            }
            name = word;
        }
        (earliest, earlier, before) = (earlier, before, word);
    }
    calls
}

/// Whether an expression in brackets can follow `word` and a `!` that negates it.
fn can_precede_negation(word: &str) -> bool {
    let keywords = [
        RustKeyword::Break,
        RustKeyword::If,
        RustKeyword::In,
        RustKeyword::Match,
        RustKeyword::Return,
        RustKeyword::While,
    ];
    keywords.iter().any(|keyword| keyword.matches(word))
}

/// Whether a path from `root` leads to a macro of the own crate or of the standard library.
fn is_near_root(root: &str) -> bool {
    let root = root.strip_prefix('$').unwrap_or(root);
    let keywords = [
        RustKeyword::Crate,
        RustKeyword::SelfValue,
        RustKeyword::Super,
    ];
    let libraries = [RustStdName::Std, RustStdName::Core, RustStdName::Alloc];
    keywords.iter().any(|keyword| keyword.matches(root))
        || libraries.iter().any(|library| library.matches(root))
}

#[cfg(test)]
mod tests {
    use super::{
        leading_name, name_places, placed_names, rust_macro_calls, rust_renames, rust_words,
    };

    #[test]
    fn a_name_stands_only_as_a_whole_word() {
        let source = "Held Held2 _Held $Held {Held} über::Held";
        let places: Vec<_> = name_places(source, "Held").collect();
        let last = source.rfind("Held").expect("last");
        assert_eq!(places, [0, source.find('{').expect("brace") + 1, last]);
        assert_eq!(name_places(source, "").count(), 0);
        assert_eq!(leading_name("größe: u8"), "größe");
        assert_eq!(leading_name("r#type: u8"), "type");
        assert_eq!(leading_name("&Held"), "");
        let named: Vec<_> = placed_names("über::{Held} ").collect();
        assert_eq!(named, [(0, "über"), (8, "Held")]);
    }

    #[test]
    fn the_words_of_a_rust_text_leave_out_its_comments() {
        let words: Vec<_> = rust_words("use a::/* b */r#type; // c\n$name \"r#\"").collect();
        let expected = [
            "use", "a", ":", ":", "type", ";", "$name", "\"", "r", "#", "\"",
        ];
        assert_eq!(words, expected);
    }

    #[test]
    fn a_rename_is_found_in_every_form_of_a_use() {
        for (source, expected) in [
            ("use base::{Held as Other, more};", &[("Held", "Other")][..]),
            (
                "pub use base::Held // a word\n    as r#type;",
                &[("Held", "type")][..],
            ),
            (
                "use base::Mode::{Fast, self as Pace};",
                &[("Mode", "Pace")][..],
            ),
            (
                "// use\nuse base::{r#use, /* use */ Held as Other};",
                &[("Held", "Other"), ("Held", "Other"), ("Held", "Other")][..],
            ),
            ("use base::Held as _;", &[][..]),
            ("pub use $path as Other; pub use a::Held as $name;", &[][..]),
            ("use base::Held;\nlet other = held as Other;", &[][..]),
            ("// use the value\nvalue as kind;", &[][..]),
        ] {
            let found: Vec<_> = rust_renames(source)
                .expect("a source read about once")
                .iter()
                .map(|rename| (rename.from, rename.to))
                .collect();
            assert_eq!(found, expected, "{source}");
        }
    }

    #[test]
    fn a_source_is_read_a_bounded_number_of_times() {
        let items = "use base::Held as Other;\n".repeat(10_000);
        assert_eq!(rust_renames(&items).map(|found| found.len()), Some(10_000));
        // Each item, and each comment, lasts to the end of the source.
        for unended in ["use (", "use /* "] {
            assert_eq!(rust_renames(&unended.repeat(10_000)), None, "{unended}");
        }
    }

    #[test]
    fn a_called_macro_is_told_by_its_path() {
        for (text, expected) in [
            (
                "shown!(Tile); crate::give! { a }",
                &[Some("shown"), Some("give")][..],
            ),
            ("$crate::inner::shown![x]", &[Some("shown")][..]),
            ("::std::println!()", &[Some("println")][..]),
            ("other::shown!(Held)", &[None][..]),
            ("$name!(Held)", &[None][..]),
            ("Held { field: vec![1] }", &[Some("vec")][..]),
            ("macro_rules! m { () => { a != (b); if !(c) {} } }", &[][..]),
            ("item!(Held)", &[Some("item")][..]),
            ("$($path:tt)+ => { $($path)+!(Held) }", &[None][..]),
            ("$($path)*! { Held } $($path)?![Held]", &[None, None][..]),
            ("crate::x; ::other::shown!(Held)", &[None][..]),
        ] {
            assert_eq!(rust_macro_calls(text), expected, "{text}");
        }
    }
}
