//! Progress checks for nested, synchronous provider passes on the current worker.

use rift_error::{RiftError, errors};
use std::cell::RefCell;

/// The place where a provider can stop without publishing partial rows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SyntaxProgress {
    /// Tree-sitter is reading the source.
    Parsing,
    /// The parser has produced this many nodes, including anonymous tokens.
    Parsed(usize),
    /// The cursor is descending the tree.
    Walking,
    /// Kept and new rows are being combined.
    Joining,
}

struct Work {
    check: Box<dyn FnMut(SyntaxProgress) -> Result<(), RiftError>>,
    error: Option<RiftError>,
}

thread_local! {
    static ACTIVE: RefCell<Option<Work>> = const { RefCell::new(None) };
}

struct Restore(Option<Work>);

impl Drop for Restore {
    fn drop(&mut self) {
        ACTIVE.replace(self.0.take());
    }
}

/// Monitor one synchronous analysis, including nested parses and retained rows.
/// A refusal stays in force through parser recovery and any later provider pass.
///
/// # Errors
/// Returns the first progress refusal or the provider's error.
pub fn with_syntax_work<T>(
    check: impl FnMut(SyntaxProgress) -> Result<(), RiftError> + 'static,
    analyze: impl FnOnce() -> Result<T, RiftError>,
) -> Result<T, RiftError> {
    let _restore = Restore(ACTIVE.replace(Some(Work {
        check: Box::new(check),
        error: None,
    })));
    let result = analyze();
    match ACTIVE.take().and_then(|work| work.error) {
        Some(error) => Err(error),
        None => result,
    }
}

pub(crate) fn proceed(stage: SyntaxProgress) -> bool {
    ACTIVE.with_borrow_mut(|active| {
        let Some(work) = active else { return true };
        if work.error.is_none() {
            work.error = (work.check)(stage).err();
        }
        work.error.is_none()
    })
}

pub(crate) fn check(index: usize) -> Result<(), RiftError> {
    if index.is_multiple_of(1024) && !proceed(SyntaxProgress::Walking) {
        return errors::index::workspace_cancelled().fail();
    }
    Ok(())
}

pub(crate) fn joining(index: usize) -> Option<()> {
    (!index.is_multiple_of(1024) || proceed(SyntaxProgress::Joining)).then_some(())
}
