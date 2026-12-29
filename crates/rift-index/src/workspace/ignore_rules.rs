//! The rules of one Git ignore file, read as Git reads them.

use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use rift_core::constants::VCS_IGNORE_FILE;
use rift_error::{RiftError, errors};
use rift_protocol::source::SOURCE_WORKSPACE_SIZE_FIELD;

use super::{WorkspaceIndexLimits, capture_io_error, read_bytes, read_denied};

/// Most rules one process writes to its log.
const RULES_LOGGED_MAX: usize = 256;

const LOG_OPERATION: &str = "index.ignore_rules";

static LEFT_OUT: rift_tracing::Mentions =
    rift_tracing::Mentions::new(LOG_OPERATION, RULES_LOGGED_MAX);

/// Most folders one process writes to its log. They have places of their own: however many
/// lines are left out, a folder that is missing as a whole is named.
const FOLDERS_LOGGED_MAX: usize = 256;

static FOLDERS_LEFT_OUT: rift_tracing::Mentions =
    rift_tracing::Mentions::new(LOG_OPERATION, FOLDERS_LOGGED_MAX);

/// The rule that stands for an ignore file Rift does not read: it hides every file in its folder.
const EVERY_FILE: &str = "*";

/// Git takes one byte-order mark at the start of an ignore file for no part of a pattern.
const UTF8_BYTE_ORDER_MARK: &[u8] = "\u{feff}".as_bytes();

/// The ignore files whose patterns are relative to `folder`, weakest first: the exclusions of
/// a repository that begins there, then the `.gitignore` in it.
///
/// As for Git, a `.gitignore` that is a symbolic link holds no rules, and exclusions may be one.
pub(super) fn ignore_files(folder: &Path) -> impl Iterator<Item = PathBuf> {
    let exclude = repository_exclude(folder).filter(|path| path.is_file());
    let ignore = Some(folder.join(VCS_IGNORE_FILE))
        .filter(|path| fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file()));
    exclude.into_iter().chain(ignore)
}

/// The exclusion file of the repository that begins at `folder`, when one does.
fn repository_exclude(folder: &Path) -> Option<PathBuf> {
    let marker = folder.join(".git");
    let kind = fs::metadata(&marker).ok()?.file_type();
    if kind.is_dir() {
        return Some(marker.join("info/exclude"));
    }
    let repository = rift_history::Repository::open(folder).ok()?;
    Some(repository.exclude_path())
}

type CompiledRules = (Arc<Gitignore>, Arc<[u8]>);

/// The rules read on a worker and any refusal the calling thread must report.
pub(super) struct ProjectRules {
    layer: Arc<Gitignore>,
    bytes: Arc<[u8]>,
    left_out: Option<RiftError>,
}

impl ProjectRules {
    /// Reports an excluded folder to the log of the discovery that requested it.
    pub(super) fn finish(self, path: &Path, directory: &Path) -> CompiledRules {
        if let Some(reason) = self.left_out {
            log_folder_left_out(path, directory, &reason);
        }
        (self.layer, self.bytes)
    }
}

/// As [`compiled_gitignore`], for one ignore file of the project at `root`.
///
/// Rift can't tell what a file past the limit ignores. Below the root such a file therefore
/// hides its own folder, and the log names it once. At the root it is refused.
pub(super) fn project_rules(
    root: &Path,
    (path, directory): (&Path, &Path),
    limits: WorkspaceIndexLimits,
    ignore_case: bool,
    previous: Option<&super::GitignoreChain>,
) -> Result<ProjectRules, RiftError> {
    let is_nested = directory != root && directory.starts_with(root);
    match compiled_gitignore(path, directory, limits, ignore_case, previous) {
        Err(error)
            if is_nested
                && error.slug() == errors::index::workspace_ignore_file_too_large::SLUG =>
        {
            let (layer, bytes) = closed_folder(directory)?;
            Ok(ProjectRules {
                layer,
                bytes,
                left_out: Some(error),
            })
        }
        compiled => compiled.map(|(layer, bytes)| ProjectRules {
            layer,
            bytes,
            left_out: None,
        }),
    }
}

/// Rules that hide every file in `directory`, beside the bytes that spell them.
fn closed_folder(directory: &Path) -> Result<CompiledRules, RiftError> {
    let mut builder = GitignoreBuilder::new(directory);
    let rules = builder
        .add_line(None, EVERY_FILE)
        .and_then(|builder| builder.build())
        .map_err(|error| unreadable_rules(directory, error))?;
    Ok((Arc::new(rules), Arc::from(EVERY_FILE.as_bytes())))
}

fn log_folder_left_out(path: &Path, directory: &Path, reason: &RiftError) {
    let path = path.display();
    if FOLDERS_LEFT_OUT.first(&path.to_string()) {
        rift_tracing::warn!(
            component = "index",
            operation = LOG_OPERATION,
            path = %path,
            folder = %directory.display(),
            reason = %reason,
            "a folder whose ignore file is too large is left out"
        );
    }
}

/// Compiles the ignore file at `path`, whose patterns are relative to `directory`, and returns
/// its bytes beside the rules. `ignore_case` is `core.ignoreCase` of the repository.
///
/// A line that is no pattern to Git decides nothing, and every other line holds. A file this
/// process has no permission to read holds no rules, as for Git. The log names both.
///
/// An ignore file is no source: `[source] workspace_size` bounds it, not the file bound.
pub(super) fn compiled_gitignore(
    path: &Path,
    directory: &Path,
    limits: WorkspaceIndexLimits,
    ignore_case: bool,
    previous: Option<&super::GitignoreChain>,
) -> Result<CompiledRules, RiftError> {
    let bytes = rule_bytes(path, limits)?;
    // Read through the same bounds even on filesystems without a reliable change time.
    if let Some(previous) = previous
        && previous.ignore_case == ignore_case
        && let Some(held) = previous.inputs.get(path)
        && held.as_ref() == bytes.as_slice()
        && let Some((_, layer)) = previous
            .layers
            .get(directory)
            .and_then(|layers| layers.iter().find(|(source, _)| source == path))
    {
        return Ok((Arc::clone(layer), Arc::clone(held)));
    }
    let mut builder = GitignoreBuilder::new(directory);
    builder
        .case_insensitive(ignore_case)
        .map_err(|error| unreadable_rules(path, error))?;
    let text = bytes.strip_prefix(UTF8_BYTE_ORDER_MARK).unwrap_or(&bytes);
    for (index, line) in text
        .split_inclusive(|byte| *byte == rift_core::line::LINE_FEED)
        .enumerate()
    {
        if let Err(reason) = add_rule(&mut builder, line, ignore_case) {
            log_rule_left_out(path, index + 1, line, &reason);
        }
    }
    let rules = builder
        .build()
        .map_err(|error| unreadable_rules(path, error))?;
    Ok((Arc::new(rules), Arc::from(bytes)))
}

fn unreadable_rules(path: &Path, error: ignore::Error) -> RiftError {
    errors::index::workspace_filesystem()
        .path(path)
        .source(error)
        .error()
}

fn rule_bytes(path: &Path, limits: WorkspaceIndexLimits) -> Result<Vec<u8>, RiftError> {
    match bounded_bytes(path, limits.workspace_bytes_max()) {
        Err(error) if read_denied(&error) => {
            let path = path.display().to_string();
            if LEFT_OUT.first(&path) {
                rift_tracing::warn!(
                    component = "index",
                    operation = LOG_OPERATION,
                    path = %path,
                    reason = %error,
                    "an ignore file that can't be read holds no rules"
                );
            }
            Ok(Vec::new())
        }
        bytes => bytes,
    }
}

/// The bytes of the ignore file at `path`, which are `maximum` at most.
fn bounded_bytes(path: &Path, maximum: usize) -> Result<Vec<u8>, RiftError> {
    let unread = |error| capture_io_error(path, error);
    let refuse_beyond = |length: u64| {
        if length <= maximum as u64 {
            return Ok(());
        }
        errors::index::workspace_ignore_file_too_large()
            .path(path)
            .field(SOURCE_WORKSPACE_SIZE_FIELD)
            .observed(length)
            .maximum(maximum)
            .fail()
    };
    let file = fs::File::open(path).map_err(unread)?;
    // The length alone refuses such a file, so none of it is read.
    refuse_beyond(file.metadata().map_err(unread)?.len())?;
    let bytes = read_bytes(file, path, maximum)?;
    refuse_beyond(bytes.len() as u64)?;
    Ok(bytes)
}

/// Adds the pattern `line` holds, if any. The error says why it is no pattern.
fn add_rule(builder: &mut GitignoreBuilder, line: &[u8], ignore_case: bool) -> Result<(), String> {
    if line.starts_with(b"#") {
        return Ok(());
    }
    let line = std::str::from_utf8(line).map_err(|error| error.to_string())?;
    // The last line can lack its line feed. Git drops the carriage return before one anyway.
    let line = line.strip_suffix('\n').unwrap_or(line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    let pattern = git_pattern(line, ignore_case)?;
    builder
        .add_line(None, &pattern)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn log_rule_left_out(path: &Path, line_number: usize, line: &[u8], reason: &str) {
    let path = path.display();
    let rule = String::from_utf8_lossy(line);
    let rule = rule.trim_end().escape_debug();
    if LEFT_OUT.first(&format!("{path}:{line_number}:{rule}")) {
        rift_tracing::info!(
            component = "index",
            operation = LOG_OPERATION,
            path = %path,
            line = line_number,
            rule = %rule,
            reason = reason,
            "a line of an ignore file that is no pattern is left out"
        );
    }
}

/// `line` as the glob parser has to see it to match what Git matches. The error says why Git
/// takes it for no pattern.
///
/// Git knows no alternation: a brace is itself. Of the white space at the end of a line it
/// drops only spaces, and [`Class`] holds what it reads in a character class.
fn git_pattern(line: &str, ignore_case: bool) -> Result<Cow<'_, str>, &'static str> {
    let line = without_trailing_spaces(line);
    if !line.contains(['{', '}', '[']) && !line.ends_with(char::is_whitespace) {
        return Ok(Cow::Borrowed(line));
    }
    let (negation, pattern) = match line.strip_prefix('!') {
        Some(pattern) => ("!", pattern),
        None => ("", line),
    };
    let mut glob = String::with_capacity(line.len() + 4);
    glob.push_str(negation);
    // A slash ties the pattern to its folder. Git also counts one in a class. The class in
    // the glob can lack that slash, or hold one the line does not have, so the glob says it.
    let names = pattern.strip_suffix('/').unwrap_or(pattern);
    if !names.contains('/') {
        glob.push_str("**/");
    } else if !names.starts_with('/') {
        glob.push('/');
    }
    let mut rest = pattern;
    while let Some((first, after)) = first_character(rest) {
        rest = match first {
            '[' => {
                let (class, after) = read_class(after, ignore_case)?;
                class.write(&mut glob);
                after
            }
            '\\' => {
                glob.push(first);
                let (quoted, after) = first_character(after).unzip();
                glob.extend(quoted);
                after.unwrap_or_default()
            }
            _ => {
                glob.extend(matches!(first, '{' | '}').then_some('\\'));
                glob.push(first);
                after
            }
        };
    }
    if glob.ends_with(char::is_whitespace) {
        // An alternation of nothing matches nothing more, and keeps the white space from the
        // builder, which trims every kind of it.
        glob.push_str("{}");
    }
    Ok(Cow::Owned(glob))
}

/// `line` without the spaces at its end. A backslash before the first of them keeps that one.
fn without_trailing_spaces(line: &str) -> &str {
    let mut end = 0;
    let mut characters = line.char_indices();
    while let Some((start, character)) = characters.next() {
        let last = match character {
            ' ' => continue,
            '\\' => characters.next().unwrap_or((start, character)),
            _ => (start, character),
        };
        end = last.0 + last.1.len_utf8();
    }
    &line[..end]
}

fn first_character(text: &str) -> Option<(char, &str)> {
    let mut characters = text.chars();
    characters
        .next()
        .map(|character| (character, characters.as_str()))
}

const CLASS_UNCLOSED: &str = "a character class that nothing closes";
const CLASS_GROUP_UNKNOWN: &str = "a character class that names an unknown group";

/// One member of a character class.
enum Member {
    One(char),
    Range(char, char),
    Group(fn(&u8) -> bool),
}

/// The bytes a character class matches for Git.
///
/// The glob parser reads a class differently: it knows neither quoted characters nor named
/// groups, extends a complete range by a `-` that follows it, refuses a range that runs
/// backwards, and lets a negated class match a slash.
struct Class {
    negated: bool,
    ignore_case: bool,
    ascii: [bool; 128],
    /// Ranges that end beyond ASCII. Git and the glob parser compare their bytes alike.
    wide: Vec<(char, char)>,
}

/// Reads the class whose opening bracket stands before `body`, and answers it with the text
/// behind it.
fn read_class(body: &str, ignore_case: bool) -> Result<(Class, &str), &'static str> {
    let negated = body.strip_prefix(['!', '^']);
    let mut class = Class {
        negated: negated.is_some(),
        ignore_case,
        ascii: [false; 128],
        wide: Vec::new(),
    };
    let mut rest = negated.unwrap_or(body);
    let mut before = None;
    loop {
        // A bracket in the first place is a member of the class.
        let (member, after) = read_member(rest, before)?;
        before = class.add(&member);
        if let Some(behind) = after.strip_prefix(']') {
            return Ok((class, behind));
        }
        rest = after;
    }
}

/// Reads the member at the start of `rest`; `before` is the character a range can begin with.
fn read_member(rest: &str, before: Option<char>) -> Result<(Member, &str), &'static str> {
    let (first, after) = first_character(rest).ok_or(CLASS_UNCLOSED)?;
    match (first, before) {
        ('-', Some(start)) if !after.starts_with(']') => {
            let (end, after) = read_character(after)?;
            Ok((Member::Range(start, end), after))
        }
        ('[', _) if after.starts_with(':') => read_group(after),
        _ => read_character(rest).map(|(one, after)| (Member::One(one), after)),
    }
}

/// Reads one character of a class. A backslash quotes the one behind it.
fn read_character(rest: &str) -> Result<(char, &str), &'static str> {
    let (first, after) = first_character(rest).ok_or(CLASS_UNCLOSED)?;
    if first != '\\' {
        return Ok((first, after));
    }
    first_character(after).ok_or(CLASS_UNCLOSED)
}

/// Reads the group, such as `[:alpha:]`, whose opening bracket stands before `rest`. Without
/// a colon before the next closing bracket, the opening one is a plain member.
fn read_group(rest: &str) -> Result<(Member, &str), &'static str> {
    let (name, after) = rest[1..].split_once(']').ok_or(CLASS_UNCLOSED)?;
    let Some(name) = name.strip_suffix(':') else {
        return Ok((Member::One('['), rest));
    };
    let group: fn(&u8) -> bool = match name {
        "alnum" => u8::is_ascii_alphanumeric,
        "alpha" => u8::is_ascii_alphabetic,
        "blank" => |byte| matches!(byte, b' ' | b'\t'),
        "cntrl" => u8::is_ascii_control,
        "digit" => u8::is_ascii_digit,
        "graph" => u8::is_ascii_graphic,
        "lower" => u8::is_ascii_lowercase,
        "print" => |byte| matches!(byte, b' '..=b'~'),
        "punct" => u8::is_ascii_punctuation,
        "space" => |byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'),
        "upper" => u8::is_ascii_uppercase,
        "xdigit" => u8::is_ascii_hexdigit,
        _ => return Err(CLASS_GROUP_UNKNOWN),
    };
    Ok((Member::Group(group), after))
}

impl Class {
    /// Adds `member`, and answers the character a range behind it can begin with.
    fn add(&mut self, member: &Member) -> Option<char> {
        match *member {
            Member::One(one) => {
                // Git compares the lower case of a name with the character as it is written.
                if !(self.ignore_case && one.is_ascii_uppercase()) {
                    self.add_one(one);
                }
                return Some(one);
            }
            Member::Range(start, end) => {
                self.add_range(start, end);
                // Git reads bytes: the last ones of a character stand behind the range.
                return (!end.is_ascii()).then_some(end);
            }
            Member::Group(group) => {
                (0..=127_u8)
                    .filter(group)
                    .for_each(|byte| self.add_byte(byte));
            }
        }
        None
    }

    fn add_one(&mut self, one: char) {
        if one.is_ascii() {
            self.add_range(one, one);
        } else {
            self.wide.push((one, one));
        }
    }

    /// Adds the characters from `start` to `end`: none when the range runs backwards. Beyond
    /// ASCII, Git compares the last byte of `start` with the first one of `end`.
    fn add_range(&mut self, start: char, end: char) {
        (0..=127_u8)
            .filter(|byte| (start..=end).contains(&char::from(*byte)))
            .for_each(|byte| self.add_byte(byte));
        if end.is_ascii() {
            return;
        }
        if start < end {
            self.wide.push((start.max('\u{7f}'), end));
            return;
        }
        let start_byte = start.encode_utf8(&mut [0; 4]).bytes().next_back();
        // The first byte of an end below U+00C0 comes after every last byte.
        let last = end.max('\u{bf}');
        self.wide.push((start_byte.map_or(start, char::from), last));
        if last != end {
            self.wide.push((end, end));
        }
    }

    fn add_byte(&mut self, byte: u8) {
        self.ascii[usize::from(byte)] = true;
        if self.ignore_case {
            self.ascii[usize::from(byte.to_ascii_lowercase())] = true;
            self.ascii[usize::from(byte.to_ascii_uppercase())] = true;
        }
    }

    /// Appends the class as the glob parser reads the same bytes from it. It matches no slash,
    /// as no class of Git does.
    ///
    /// A negated class is written as the characters it leaves over. One with characters
    /// beyond ASCII stays negated, since their single bytes have no spelling of their own.
    fn write(&self, glob: &mut String) {
        let complement = self.negated && self.wide.is_empty();
        let holds = |byte: u8| match byte {
            b'/' => self.negated && !complement,
            _ => self.ascii[usize::from(byte)] != complement,
        };
        glob.push('[');
        glob.extend((self.negated && !complement).then_some('!'));
        // The parser takes `]` for a member in the first place only, and `!` and `^` in every
        // other one. No name holds a null character.
        glob.push(if holds(b']') { ']' } else { '\0' });
        let members: Vec<u8> = (1..=127_u8)
            .filter(|byte| !matches!(byte, b']' | b'-') && holds(*byte))
            .collect();
        for run in members.chunk_by(|one, next| one + 1 == *next) {
            if let [start, .., end] = run {
                push_range(glob, (char::from(*start), char::from(*end)));
            } else {
                glob.extend(run.iter().copied().map(char::from));
            }
        }
        for range in &self.wide {
            push_range(glob, *range);
        }
        if complement {
            push_range(glob, ('\u{80}', char::MAX));
        }
        // In the last place a `-` is itself.
        glob.extend(holds(b'-').then_some('-'));
        glob.push(']');
    }
}

fn push_range(glob: &mut String, (start, end): (char, char)) {
    glob.extend([start, '-', end]);
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    use rift_core::{SourceVisibility, TextFileInclusion};

    use super::*;
    use crate::WorkspaceIndex;

    /// Each file a set of rules, with every name Rift can serve that it could decide about.
    const RULES: &[(&[u8], &[&str])] = &[
        (
            b"{a,b\n*.log\n!keep.log\n",
            &["{a,b", "a", "b", "x.log", "keep.log"],
        ),
        (b"{a,b}\n", &["{a,b}", "a", "b"]),
        (b"a{1,2}.rs\n", &["a{1,2}.rs", "a1.rs", "a2.rs"]),
        (b"q\\{x\\}\n", &["q{x}", "qx"]),
        (b"[{]z\n", &["{z", "z"]),
        (
            b"[z-a]x\n*.log\n!keep.log\n",
            &["zx", "ax", "mx", "x.log", "keep.log"],
        ),
        (b"[!z-a]x\n", &["zx", "mx"]),
        (b"[z-ab]x\n", &["zx", "ax", "bx"]),
        (b"[a-c]x\n", &["ax", "bx", "dx"]),
        (b"[]a]x\n", &["]x", "ax", "bx"]),
        (b"[a-c-e]x\n", &["ax", "cx", "-x", "dx", "ex"]),
        (b"[a-a]x\n[!-a]y\n", &["ax", "-x", "-y", "ay", "by"]),
        (b"a[!b]c\n", &["a/c", "abc", "axc", "a-c"]),
        (b"*[!x].log\n", &["dir/.log", "x.log", "y.log"]),
        (b"x[+-9]y\n", &["x/y", "x1y", "x.y"]),
        (b"[a/]b\n![/]c\n", &["ab", "d/ab", "c"]),
        (
            b"[!]a]x\n[]-a]y\n",
            &["]x", "ax", "bx", "]y", "^y", "ay", "by"],
        ),
        (
            b"[!!]x\n[!^]y\n[+!^]z\n",
            &["!x", "ax", "^y", "ay", "!z", "^z", "az"],
        ),
        (b"[]!-]x\n", &["]x", "!x", "-x", "ax"]),
        (
            b"[\xc3\xa9]x\n[\xc3\xa9]*.log\n",
            &["\u{e9}x", "\u{e9}.log", "e.log"],
        ),
        (
            b"[\xc3\xa9-\xc3\x89]*.log\n",
            &["\u{a9}.log", "\u{e9}.log", "\u{20ac}.log"],
        ),
        (
            b"[\xc3\xa9-\xc2\xa1]*.log\n",
            &["\u{a3}.log", "\u{a1}.log", "\u{20ac}.log"],
        ),
        (b"[a-\xc3\xa9]*.log\n", &["\u{e9}.log", "b.log", "B.log"]),
        (
            b"[!a]*.log\n[!\xc3\xa9]*.txt\n",
            &["\u{e9}.log", "a.log", "\u{e9}.txt", "d/b.txt"],
        ),
        (
            b"a[!\xc3\xa9]c\n[a-\xc3\xa9-+]x\n",
            &["a/c", "abc", "-x", "+x", "bx"],
        ),
        (b"[-1]x\n[a-]y\n", &["-x", "1x", "[x", "-y", "ay", "by"]),
        (b"[abc\nq[\n*.log\n", &["[abc", "a", "q[", "q", "x.log"]),
        (b"foo\\\n*.log\n!keep.log\n", &["foo", "x.log", "keep.log"]),
        (
            b"foo\\\r\n*.log\r\n!keep.log\r\n",
            &["foo", "x.log", "keep.log"],
        ),
        (b"\xef\xbb\xbfbom.rs\nnext.rs\n", &["bom.rs", "next.rs"]),
        (
            b"\xef\xbb\xbf\xef\xbb\xbfbom.rs\nnext.rs\n",
            &["bom.rs", "next.rs"],
        ),
        (
            b"caf\xe9.py\n*.log\n!keep.log\n",
            &["cafe.py", "caf\u{e9}.py", "x.log", "keep.log"],
        ),
        (b"# caf\xe9 {a,b\n*.log\n", &["a", "x.log"]),
        (b"!\n/\n \n\\\n*.log\n", &["a", "x.log"]),
        (b"last.rs\r", &["last.rs"]),
        (b"spaces.rs  \n", &["spaces.rs"]),
        (
            b"spaces.rs\\   \ndrop.rs\\\\  \n",
            &["spaces.rs", "spaces.rs ", "drop.rs"],
        ),
        (b"Icon\r\r\n", &["Icon", "Icon/x.rs", "Icon\r"]),
        (
            b"foo\t\nbar \t\nbaz\t \n",
            &["foo", "foo\t", "bar", "bar \t", "baz", "baz\t"],
        ),
        (
            b"qux\\\t\nnb.rs\xc2\xa0\n!Icon\r\r\n",
            &["qux", "qux\t", "nb.rs", "nb.rs\u{a0}"],
        ),
        (b"[\\]]x\n[\\]a]y\n", &["]x", "x", "]y", "ay", "by"]),
        (
            b"[a\\-c]x\n[a-\\c]y\n[\\!a]z\n",
            &["-x", "bx", "by", "!z", "az", "bz"],
        ),
        (
            b"[[:alpha:]]x\n[[:digit:]_]y\n",
            &["mx", "1x", "[x", "1y", "_y", "ay"],
        ),
        (b"[![:upper:]]x\n[[:upper:]]y\n", &["Ax", "ax", "Ay", "ay"]),
        (
            b"[[:space:]]x\n[[:punct:]]y\n",
            &[" x", "\tx", "ax", "!y", "ay"],
        ),
        (
            b"[[:alpha]x\n[[:none:]]y\n*.log\n",
            &["ax", "d/:x", "ny", "x.log"],
        ),
        (b"[[:alpha:]-z]x\n", &["-x", "zx", "1x"]),
        (
            b"Build/\n[A]x\n[A-C]y\n",
            &["build/a", "Build/a", "ax", "by"],
        ),
        (b"[!A]z\n*.LOG\n", &["az", "bz", "x.log"]),
        (b"\\!kept\n\\#hash\n", &["!kept", "#hash", "kept"]),
        (
            b"d\xc3\xa9j\xc3\xa0/\n",
            &["d\u{e9}j\u{e0}/x.rs", "deja/x.rs"],
        ),
    ];

    /// The `names` that Git ignores in the repository at `root`, by the rules in it alone.
    fn ignored_by_git(root: &Path, names: &[&str], ignore_case: bool) -> Vec<String> {
        let mut git = Command::new("git")
            .current_dir(root)
            .args(["-c", "core.excludesFile=.git/none"])
            .args(["-c", &format!("core.ignoreCase={ignore_case}")])
            .args(["check-ignore", "--no-index", "--stdin", "-z"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("git runs");
        let mut input = git.stdin.take().expect("standard input");
        input.write_all(names.join("\0").as_bytes()).expect("names");
        drop(input);
        let output = git.wait_with_output().expect("git answers");
        assert!(matches!(output.status.code(), Some(0 | 1)), "{output:?}");
        let answer = String::from_utf8(output.stdout).expect("UTF-8 names");
        answer.split_terminator('\0').map(str::to_owned).collect()
    }

    fn repository() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path().canonicalize().expect("canonical root");
        rift_history::fixture::init(&root);
        fs::create_dir_all(root.join(".git/info")).expect("repository folder");
        fs::write(root.join(".git/info/exclude"), "").expect("no exclusions");
        (directory, root)
    }

    fn indexed(root: &Path, limits: WorkspaceIndexLimits) -> Result<WorkspaceIndex, RiftError> {
        WorkspaceIndex::build(
            root,
            limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
    }

    fn source_paths(root: &Path) -> Vec<String> {
        source_paths_within(root, WorkspaceIndexLimits::default())
    }

    fn source_paths_within(root: &Path, limits: WorkspaceIndexLimits) -> Vec<String> {
        let index = indexed(root, limits).expect("no ignore file stops the index");
        index
            .files()
            .map(|file| file.path().as_str().to_owned())
            .collect()
    }

    fn assert_decides_as_git(path: &Path, root: &Path, ignore_case: bool) {
        for (rules, names) in RULES {
            fs::write(path, rules).expect("ignore file");
            let limits = WorkspaceIndexLimits::default();
            let (compiled, bytes) =
                compiled_gitignore(path, root, limits, ignore_case, None).expect("rules");
            let ignored: Vec<_> = names
                .iter()
                .copied()
                .filter(|name| {
                    compiled
                        .matched_path_or_any_parents(root.join(name), false)
                        .is_ignore()
                })
                .collect();
            let rules_text = String::from_utf8_lossy(rules);
            assert_eq!(&*bytes, *rules);
            assert_eq!(
                ignored,
                ignored_by_git(root, names, ignore_case),
                "{}: {rules_text:?}, core.ignoreCase={ignore_case}",
                path.display()
            );
        }
        fs::write(path, "").expect("no rules");
    }

    #[test]
    fn every_line_decides_what_it_decides_for_git() {
        let (_directory, root) = repository();
        for file in [".gitignore", ".git/info/exclude"] {
            for ignore_case in [false, true] {
                assert_decides_as_git(&root.join(file), &root, ignore_case);
            }
        }
    }

    #[test]
    fn an_index_compares_case_as_the_repository_does() {
        for (ignore_case, expected) in [
            ("true", vec!["lib.rs"]),
            ("false", vec!["build/out.rs", "lib.rs"]),
        ] {
            let (_directory, root) = repository();
            rift_history::fixture::git(&root, &["config", "core.ignoreCase", ignore_case]);
            fs::create_dir(root.join("build")).expect("folder");
            for path in ["build/out.rs", "lib.rs"] {
                fs::write(root.join(path), "pub fn x() {}\n").expect("source");
            }
            fs::write(root.join(".gitignore"), "Build/\n").expect("ignore file");
            assert_eq!(
                source_paths(&root),
                expected,
                "core.ignoreCase={ignore_case}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_ignore_file_holds_no_rules() {
        let (_directory, root) = repository();
        let outside = tempfile::tempdir().expect("folder outside the project");
        fs::create_dir(root.join("nested")).expect("folder");
        for path in ["lib.rs", "nested/hidden.rs"] {
            fs::write(root.join(path), "pub fn x() {}\n").expect("source");
        }
        let rules = outside.path().join("rules");
        fs::write(&rules, "!hidden.rs\nlib.rs\n").expect("linked rules");
        fs::write(root.join(".git/info/exclude"), "hidden.rs\n").expect("exclusions");
        for link in [".gitignore", "nested/.gitignore"] {
            std::os::unix::fs::symlink(&rules, root.join(link)).expect("linked ignore file");
        }
        let names = ["lib.rs", "nested/hidden.rs"];
        assert_eq!(ignored_by_git(&root, &names, false), ["nested/hidden.rs"]);
        assert_eq!(source_paths(&root), ["lib.rs"]);
    }

    #[test]
    fn an_index_applies_the_lines_around_one_that_is_no_pattern() {
        let names = ["a.rs", "drop1.rs", "keep1.rs", "zx.rs"];
        for file in [".gitignore", ".git/info/exclude", "nested/.gitignore"] {
            for broken in [
                b"foo\\".as_slice(),
                b"[abc",
                b"{a,b",
                b"caf\xe9.rs",
                b"[z-y]q",
            ] {
                let (_directory, root) = repository();
                fs::create_dir(root.join("nested")).expect("folder");
                for name in names {
                    fs::write(root.join("nested").join(name), "pub fn x() {}\n").expect("source");
                }
                let rules = [
                    b"drop*.rs\n".as_slice(),
                    broken,
                    b"\nkeep*.rs\n!keep1.rs\nz*\n",
                ];
                fs::write(root.join(file), rules.concat()).expect("ignore file");
                let expected = ["nested/a.rs", "nested/keep1.rs"];
                assert_eq!(source_paths(&root), expected, "{file}: {broken:?}");
            }
        }
    }

    #[test]
    fn the_exclusions_of_a_nested_repository_hold_below_it() {
        let (_directory, root) = repository();
        let nested = root.join("nested");
        fs::create_dir(&nested).expect("nested folder");
        rift_history::fixture::init(&nested);
        fs::create_dir_all(nested.join(".git/info")).expect("repository folder");
        fs::write(
            nested.join(".git/info/exclude"),
            "caf\u{e9}\n{a,b\ngone.rs\n",
        )
        .expect("exclusions");
        for path in ["gone.rs", "nested/gone.rs", "nested/kept.rs"] {
            fs::write(root.join(path), "pub fn x() {}\n").expect("source");
        }
        assert_eq!(source_paths(&root), ["gone.rs", "nested/kept.rs"]);
    }

    /// Bounds of 64 bytes for one source and 1,024 bytes for all of them.
    fn small_limits() -> WorkspaceIndexLimits {
        WorkspaceIndexLimits::new(16, 64, 1_024, 8).expect("bounds")
    }

    /// Rules that ignore `drop.rs`, in a file of `length` bytes.
    fn padded_rules(length: usize) -> String {
        let rule = "\ndrop.rs\n";
        format!("{}{rule}", "#".repeat(length - rule.len()))
    }

    #[test]
    fn an_ignore_file_holds_beyond_the_bound_of_one_source() {
        for file in [".gitignore", ".git/info/exclude", "nested/.gitignore"] {
            let (_directory, root) = repository();
            fs::create_dir(root.join("nested")).expect("folder");
            for path in ["nested/drop.rs", "nested/kept.rs"] {
                fs::write(root.join(path), "pub fn x() {}\n").expect("source");
            }
            fs::write(root.join(file), padded_rules(1_024)).expect("ignore file");
            let served = source_paths_within(&root, small_limits());
            assert_eq!(served, ["nested/kept.rs"], "{file}");
        }
    }

    #[test]
    fn a_nested_ignore_file_beyond_the_workspace_bound_leaves_out_its_folder_alone() {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()
            .expect("capture records");
        let (_directory, root) = repository();
        fs::create_dir_all(root.join("nested/deep")).expect("folders");
        for path in ["lib.rs", "nested/kept.rs", "nested/deep/kept.rs"] {
            fs::write(root.join(path), "pub fn x() {}\n").expect("source");
        }
        // More lines without a pattern than the log names.
        let broken = "\\\n".repeat(RULES_LOGGED_MAX + 1);
        fs::write(root.join(".gitignore"), broken).expect("ignore file");
        fs::write(root.join("nested/.gitignore"), padded_rules(1_025)).expect("ignore file");
        fs::write(root.join("nested/deep/.gitignore"), "!kept.rs\n").expect("ignore file");
        for _ in 0..3 {
            assert_eq!(source_paths_within(&root, small_limits()), ["lib.rs"]);
        }
        let records = drain.queued_records();
        let named = records.iter().filter(|record| {
            record.message() == "a folder whose ignore file is too large is left out"
        });
        assert_eq!(named.count(), 1, "{records:?}");
    }

    #[test]
    fn an_ignore_file_of_the_root_beyond_the_workspace_bound_is_refused_as_one() {
        for file in [".gitignore", ".git/info/exclude"] {
            let (_directory, root) = repository();
            fs::write(root.join(file), padded_rules(1_025)).expect("ignore file");
            let error = indexed(&root, small_limits()).expect_err("a file past the bound");
            let text = error.to_string();
            assert!(text.contains("ignore file exceeds"), "{file}: {text}");
            assert!(text.contains("workspace_size"), "{file}: {text}");
        }
    }

    #[test]
    fn the_log_names_a_line_that_is_no_pattern_once() {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("info")
            .install()
            .expect("capture records");
        let (_directory, root) = repository();
        let path = root.join(".gitignore");
        fs::write(&path, b"*.log\nfoo\\\ncaf\xe9\n").expect("ignore file");
        for _ in 0..3 {
            compiled_gitignore(&path, &root, WorkspaceIndexLimits::default(), false, None)
                .expect("rules");
        }
        let named = drain
            .queued_records()
            .into_iter()
            .filter(|record| {
                record.message() == "a line of an ignore file that is no pattern is left out"
            })
            .count();
        assert_eq!(named, 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_closed_ignore_file_holds_no_rules() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_directory, root) = repository();
        let path = root.join(".gitignore");
        fs::write(&path, "lib.rs\n").expect("ignore file");
        fs::write(root.join("lib.rs"), "pub fn x() {}\n").expect("source");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("closed file");
        if fs::File::open(&path).is_ok() {
            eprintln!("skipped: this process reads files closed to it");
            return;
        }
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()
            .expect("capture records");
        compiled_gitignore(&path, &root, WorkspaceIndexLimits::default(), false, None)
            .expect("no rules");
        let records = drain.queued_records();
        let served = source_paths(&root);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("open file");
        assert_eq!(served, ["lib.rs"]);
        assert_eq!(records.len(), 1, "{records:?}");
    }
}
