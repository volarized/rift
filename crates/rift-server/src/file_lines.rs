//! One-based lines of byte offsets in the files one answer names.

use std::collections::BTreeMap;

use rift_core::line::{line_of, line_starts};

#[cfg(test)]
thread_local! {
    /// The texts this thread scanned for their line starts.
    pub(crate) static SCANNED_TEXTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The line starts of each file one answer names. A file is scanned once, however many of its
/// declarations the answer places.
#[derive(Debug, Default)]
pub(crate) struct FileLines {
    starts: BTreeMap<String, Vec<usize>>,
}

impl FileLines {
    /// The one-based line that holds byte `offset` of `text`, the text of the file at `path`.
    /// One value serves one text for each path.
    pub(crate) fn line(&mut self, path: &str, text: &str, offset: u64) -> u64 {
        if let Some(starts) = self.starts.get(path) {
            return line_of(starts, offset);
        }
        #[cfg(test)]
        SCANNED_TEXTS.set(SCANNED_TEXTS.get() + 1);
        let starts = line_starts(text);
        let line = line_of(&starts, offset);
        self.starts.insert(path.to_owned(), starts);
        line
    }
}

#[cfg(test)]
mod tests {
    use super::{FileLines, SCANNED_TEXTS};

    #[test]
    fn a_file_is_scanned_once_for_all_its_offsets() {
        let mut lines = FileLines::default();
        let before = SCANNED_TEXTS.get();
        let text = "// caf\u{e9}\r\nfn a() {}\n\nfn b() {}";
        let b = text.find("fn b").expect("the second declaration") as u64;
        assert_eq!(lines.line("a.rs", text, 0), 1);
        assert_eq!(lines.line("a.rs", text, 10), 2);
        assert_eq!(lines.line("a.rs", text, b), 4);
        assert_eq!(SCANNED_TEXTS.get() - before, 1);
        assert_eq!(lines.line("b.rs", "\nfn c() {}\n", 1), 2);
        assert_eq!(SCANNED_TEXTS.get() - before, 2);
    }
}
