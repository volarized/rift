//! Length-preserving blanking of the keywords the pinned grammar lacks.
//!
//! tree-sitter-rust 0.24.2 accepts no `const` in `impl_item`, `trait_item`,
//! `closure_expression`, `trait_bounds`, or `abstract_type` (`grammar.js`
//! `:493-519`, `:531-538`, `:895-906`, `:1295-1308`), so the standard library's
//! `impl [const] FnOnce(T)`, `const impl Default for String`, and
//! `const unsafe impl` parse as errors, and the declarations inside an error
//! lose their container. The provider parses a copy with those keywords
//! overwritten by spaces of the same length: every byte offset the tree
//! reports is an offset of the authored text, which the walk reads names,
//! signatures, and documentation from.
//!
//! Nor does it accept `safe` before the functions and statics of a foreign block
//! (`function_modifiers`, `static_item`), so each `safe fn` marked its file as one with
//! errors.

use std::borrow::Cow;
use std::ops::Range;

use super::{RustGrammarSyntaxKind as K, RustKeyword};

/// The source with each keyword the grammar lacks blanked: the const-trait forms and
/// `safe` before `fn` or `static`. Borrowed when none occurs.
pub(super) fn blank_unknown_keywords(text: &str) -> Cow<'_, str> {
    match blank_const_trait_keywords(text) {
        Cow::Borrowed(text) => blank_keyword(text, RustKeyword::Safe, safe_range),
        Cow::Owned(text) => {
            let blanked = blank_keyword(&text, RustKeyword::Safe, safe_range);
            Cow::Owned(blanked.into_owned())
        }
    }
}

/// The source with each const-trait form blanked: `[const]`, `~const`,
/// `const` before `impl`, `trait`, `unsafe impl`, `unsafe trait`, or a
/// closure, and `const` after `impl`. Borrowed when no form occurs.
fn blank_const_trait_keywords(text: &str) -> Cow<'_, str> {
    blank_keyword(text, RustKeyword::Const, blanked_range)
}

/// The source with the bytes blanked that `blanked_range` answers for each place at which
/// `keyword` is spelled.
fn blank_keyword(
    text: &str,
    keyword: RustKeyword,
    blanked_range: impl Fn(&[u8], usize) -> Option<Range<usize>>,
) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut blanked: Option<String> = None;
    let mut copied = 0;
    for (start, _) in text.match_indices(keyword.as_str()) {
        let Some(range) = blanked_range(bytes, start) else {
            continue;
        };
        let target = blanked.get_or_insert_with(|| String::with_capacity(text.len()));
        target.push_str(&text[copied..range.start]);
        target.extend(std::iter::repeat_n(' ', range.len()));
        copied = range.end;
    }
    match blanked {
        None => Cow::Borrowed(text),
        Some(mut target) => {
            target.push_str(&text[copied..]);
            Cow::Owned(target)
        }
    }
}

/// The pinned grammar parses the empty supertrait list in `trait T: where ...`
/// as a bounds error. Blank its checked colon and preserve authored byte offsets.
pub(super) fn blank_empty_trait_bounds(
    text: &str,
    root: tree_sitter::Node<'_>,
    limits: crate::SyntaxLimits,
) -> Option<String> {
    if !root.has_error() || !text.contains(RustKeyword::Where.as_str()) {
        return None;
    }
    let mut pending = vec![root];
    let mut budget = 0;
    let mut result = None;
    while let Some(node) = pending.pop() {
        budget = limits.advance(budget, 1, limits.syntax_elements_max())?;
        if node.is_error()
            && node
                .parent()
                .is_some_and(|parent| parent.kind_id() == K::TraitItem.id())
            && let Some(colon) = empty_supertrait_colon(node, text)
        {
            result
                .get_or_insert_with(|| text.to_owned())
                .replace_range(colon, " ");
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            budget = limits.advance(budget, 1, limits.syntax_elements_max())?;
            if child.has_error() {
                pending.push(child);
            }
        }
    }
    result
}

fn empty_supertrait_colon(node: tree_sitter::Node<'_>, text: &str) -> Option<Range<usize>> {
    let bounds = node
        .child(0)
        .filter(|child| child.kind_id() == K::TraitBounds.id())?;
    let colon = bounds
        .child(0)
        .filter(|child| child.kind_id() == K::Colon.id())?;
    let keyword = bounds.child(1).filter(tree_sitter::Node::is_error)?;
    (colon.start_byte() == node.start_byte()
        && text.get(colon.byte_range()) == Some(K::Colon.as_str())
        && text.get(keyword.byte_range()) == Some(RustKeyword::Where.as_str()))
    .then_some(colon.byte_range())
}

/// The bytes to blank for the `const` spelled at `start`; `None` when it is
/// no const-trait form: a `const` item, `const fn`, `const` block, or part
/// of a longer identifier. Every returned boundary sits on an ASCII byte.
fn blanked_range(bytes: &[u8], start: usize) -> Option<Range<usize>> {
    let end = start + RustKeyword::Const.as_str().len();
    let after = bytes.get(end).copied();
    if after.is_some_and(is_identifier_byte) {
        return None;
    }
    match start.checked_sub(1).map(|before| bytes[before]) {
        Some(b'~') => return Some(start - 1..end),
        Some(b'[') if after == Some(b']') => return Some(start - 1..end + 1),
        Some(before) if is_identifier_byte(before) => return None,
        _ => {}
    }
    (precedes_blanked_form(bytes, end)
        || previous_word(bytes, start) == RustKeyword::Impl.as_str().as_bytes())
    .then_some(start..end)
}

/// The bytes of the `safe` spelled at `start` when it qualifies a function or a static;
/// `None` for a name, such as `safe` in `let safe = 1`, for part of a longer identifier, as
/// in `unsafe fn`, and for a macro variable `$safe`.
fn safe_range(bytes: &[u8], start: usize) -> Option<Range<usize>> {
    let end = start + RustKeyword::Safe.as_str().len();
    let before = start.checked_sub(1).map(|before| bytes[before]);
    if before.is_some_and(|byte| is_identifier_byte(byte) || matches!(byte, b'$' | b'#'))
        || bytes
            .get(end)
            .is_none_or(|after| !after.is_ascii_whitespace())
    {
        return None;
    }
    let next = word_at(bytes, skip_whitespace(bytes, end));
    [RustKeyword::Fn, RustKeyword::Static]
        .iter()
        .any(|keyword| next == keyword.as_str().as_bytes())
        .then_some(start..end)
}

/// Where the item starts in the authored `text` whose element starts at `start`: at its
/// `safe` when the parsed copy has none there, and otherwise at `start`.
pub(super) fn authored_start(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let safe = RustKeyword::Safe.as_str().as_bytes();
    let before = bytes.get(..start).unwrap_or_default().trim_ascii_end();
    before
        .ends_with(safe)
        .then(|| before.len() - safe.len())
        .and_then(|at| safe_range(bytes, at))
        .filter(|blanked| skip_whitespace(bytes, blanked.end) == start)
        .map_or(start, |blanked| blanked.start)
}

/// Whether the tokens after a `const` ending at `end` are `impl`, `trait`,
/// `unsafe impl`, `unsafe trait`, or open a closure (`|`, `||`, `move`).
fn precedes_blanked_form(bytes: &[u8], end: usize) -> bool {
    let next = skip_whitespace(bytes, end);
    match word_at(bytes, next) {
        word if word == RustKeyword::Impl.as_str().as_bytes()
            || word == RustKeyword::Trait.as_str().as_bytes()
            || word == RustKeyword::Move.as_str().as_bytes() =>
        {
            true
        }
        word if word == RustKeyword::Unsafe.as_str().as_bytes() => matches!(
            word_at(bytes, skip_whitespace(bytes, next + RustKeyword::Unsafe.as_str().len())),
            word if word == RustKeyword::Impl.as_str().as_bytes() || word == RustKeyword::Trait.as_str().as_bytes()
        ),
        b"" => bytes.get(next) == Some(&b'|'),
        _ => false,
    }
}

/// The identifier ending at the last non-whitespace byte before `start`.
fn previous_word(bytes: &[u8], start: usize) -> &[u8] {
    let Some(last) = bytes[..start]
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
    else {
        return b"";
    };
    let first = bytes[..=last]
        .iter()
        .rposition(|byte| !is_identifier_byte(*byte))
        .map_or(0, |separator| separator + 1);
    &bytes[first..=last]
}

/// The identifier starting at `position`; empty when none starts there.
fn word_at(bytes: &[u8], position: usize) -> &[u8] {
    let rest = bytes.get(position..).unwrap_or_default();
    let length = rest
        .iter()
        .position(|byte| !is_identifier_byte(*byte))
        .unwrap_or(rest.len());
    &rest[..length]
}

fn skip_whitespace(bytes: &[u8], position: usize) -> usize {
    bytes
        .get(position..)
        .and_then(|rest| rest.iter().position(|byte| !byte.is_ascii_whitespace()))
        .map_or(bytes.len(), |offset| position + offset)
}

/// Bytes an identifier can hold; any non-ASCII byte counts, so a `const`
/// inside a Unicode identifier is never blanked.
const fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || !byte.is_ascii()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each form the grammar lacks, as the standard library spells it.
    const FORMS: [&str; 9] = [
        "const impl Default for Plain {}",
        "impl const Clone for Plain {}",
        "const unsafe impl Send for Plain {}",
        "pub const trait Measure {}",
        "pub const unsafe trait Raw {}",
        "fn call<F: [const] FnOnce() -> u8>(f: F) -> u8 { f() }",
        "fn old<F: ~const FnOnce() -> u8>(f: F) -> u8 { f() }",
        "fn closure() { let f = const || 1; }",
        "fn moved() { let f = const move |x: u8| x; }",
    ];

    #[test]
    fn test_every_form_is_blanked_with_its_byte_length_kept() {
        for form in FORMS {
            let blanked = blank_const_trait_keywords(form);
            assert_eq!(blanked.len(), form.len(), "form: {form}");
            assert!(!blanked.contains("const"), "form: {form} -> {blanked}");
            for (authored, parsed) in form.bytes().zip(blanked.bytes()) {
                assert!(authored == parsed || parsed == b' ', "form: {form}");
            }
        }
    }

    #[test]
    fn test_const_items_functions_blocks_and_identifiers_stay_as_authored() {
        let text = "const LIMIT: u8 = 1;\nconst fn f() {}\nconst unsafe fn g() {}\n\
                    fn h() { const { 1 }; let constant = [const { 0 }; 2]; }\n\
                    #[const_trait]\nstruct constimpl;\nimpl Plain { const X: u8 = 0; }\n\
                    fn é() { let éconst = 1; }\n\
                    fn bare<T: Copy + const SimdExt, F: const FnOnce()>() {}\n";
        assert!(matches!(blank_const_trait_keywords(text), Cow::Borrowed(_)));
    }

    #[test]
    fn test_safe_is_blanked_only_before_a_function_or_a_static() {
        for (authored, parsed) in [
            ("pub safe fn at();", "pub      fn at();"),
            ("safe static mut A: u8;", "     static mut A: u8;"),
            (
                "const impl A for B {}\nsafe  fn at();",
                "      impl A for B {}\n      fn at();",
            ),
        ] {
            assert_eq!(blank_unknown_keywords(authored), parsed);
        }
        for kept in [
            "unsafe fn at();",
            "fn safe() { let safe = 1; safe; }",
            "éunsafe fn at();",
            "$safe fn at();",
            "safe fnord",
            "safe",
        ] {
            assert!(
                matches!(blank_unknown_keywords(kept), Cow::Borrowed(_)),
                "{kept}"
            );
        }
    }

    #[test]
    fn test_an_item_starts_at_its_authored_safe() {
        for (text, start, authored) in [
            ("a; safe  fn at();", 9, 3),
            ("safe static A: u8;", 5, 0),
            ("unsafe fn at();", 7, 7),
            ("pub safe fn at();", 0, 0),
            ("fn at();", 0, 0),
            ("safe; fn at();", 6, 6),
        ] {
            assert_eq!(authored_start(text, start), authored, "{text}");
        }
    }

    #[test]
    fn test_only_the_form_bytes_change_around_multibyte_text() {
        let text = "/// Café.\nconst impl Default for Café {}\n";
        let blanked = blank_const_trait_keywords(text);
        assert_eq!(blanked, "/// Café.\n      impl Default for Café {}\n");
    }

    /// Files a walk of the installed `rust-src` reads at most: the 1.98 component
    /// ships about 2,900 `.rs` files under `library`.
    const RUST_SRC_FILES_MAX: usize = 20_000;

    /// The `library` folder of the active toolchain's `rust-src` component, when the
    /// toolchain carries it. `RUSTUP_AUTO_INSTALL=0` keeps rustup from installing a
    /// toolchain the workspace pins but the machine lacks.
    fn installed_rust_src() -> Option<std::path::PathBuf> {
        let output = std::process::Command::new("rustc")
            .args(["--print", "sysroot"])
            .env("RUSTUP_AUTO_INSTALL", "0")
            .output()
            .ok()?;
        let sysroot = String::from_utf8(output.stdout).ok()?;
        let library = std::path::Path::new(sysroot.trim()).join("lib/rustlib/src/rust/library");
        library.is_dir().then_some(library)
    }

    /// Every `.rs` file below `root`, at most `RUST_SRC_FILES_MAX` of them.
    fn rust_files(root: std::path::PathBuf) -> Vec<std::path::PathBuf> {
        let mut pending = vec![root];
        let mut files = Vec::new();
        while let Some(directory) = pending.pop() {
            let entries = std::fs::read_dir(&directory).expect("a rust-src folder lists");
            for entry in entries {
                let path = entry.expect("a rust-src entry reads").path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    files.push(path);
                }
            }
            assert!(
                files.len() <= RUST_SRC_FILES_MAX,
                "the rust-src walk stays within its bound: files={}, files_max={RUST_SRC_FILES_MAX}",
                files.len()
            );
        }
        files
    }

    /// The standard library spells the const-trait forms, so its own sources are the
    /// text the blanking must hold byte offsets over. A toolchain without the
    /// `rust-src` component carries none of it, and the test has nothing to read.
    #[test]
    fn test_every_installed_rust_src_file_keeps_its_byte_length() {
        let Some(library) = installed_rust_src() else {
            eprintln!("the active toolchain carries no rust-src component");
            return;
        };
        let files = rust_files(library);
        let mut blanked_files = 0_usize;
        for path in &files {
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            let blanked = blank_const_trait_keywords(&text);
            assert_eq!(blanked.len(), text.len(), "{}", path.display());
            if matches!(blanked, Cow::Owned(_)) {
                blanked_files += 1;
            }
        }
        assert!(!files.is_empty(), "rust-src holds Rust files");
        assert!(
            blanked_files > 0,
            "the standard library spells at least one const-trait form"
        );
    }
}
