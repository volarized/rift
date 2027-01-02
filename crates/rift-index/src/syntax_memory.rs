//! Reserve before parsing and grow the charge before materializing syntax rows.

use rift_error::{RiftError, errors};
use rift_syntax::{HeldTree, SyntaxDocument, SyntaxProgress};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

type Exclusive = dyn Fn() -> Option<Box<dyn Send>> + Send + Sync;
type Reserve = dyn Fn(u64) -> Option<Box<dyn Send>> + Send + Sync;

/// Account for concurrent sources, including in an index built outside a server.
#[derive(Clone)]
pub(crate) struct SyntaxMemory {
    limit: u64,
    reserve: Arc<Reserve>,
    wait: bool,
    competing: Arc<dyn Fn() -> bool + Send + Sync>,
    exclusive: Option<Arc<Exclusive>>,
}

impl std::fmt::Debug for SyntaxMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyntaxMemory")
            .field("limit", &self.limit)
            .field("wait", &self.wait)
            .finish_non_exhaustive()
    }
}

struct Local(Arc<AtomicU64>, u64);

impl Drop for Local {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, Ordering::AcqRel);
    }
}

impl Default for SyntaxMemory {
    fn default() -> Self {
        Self::local(rift_protocol::configuration::SERVER_MEMORY_DEFAULT)
    }
}

impl SyntaxMemory {
    pub(crate) fn local(limit: u64) -> Self {
        let used = Arc::new(AtomicU64::default());
        Self::new(limit, move |bytes| {
            used.fetch_update(Ordering::AcqRel, Ordering::Acquire, |total| {
                total.checked_add(bytes).filter(|sum| *sum <= limit)
            })
            .ok()?;
            Some(Box::new(Local(Arc::clone(&used), bytes)))
        })
    }

    pub(crate) fn new(
        limit: u64,
        reserve: impl Fn(u64) -> Option<Box<dyn Send>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            limit,
            reserve: Arc::new(reserve),
            wait: false,
            competing: Arc::new(|| true),
            exclusive: None,
        }
    }

    pub(crate) fn with_competition(
        mut self,
        competing: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.competing = Arc::new(competing);
        self
    }

    pub(crate) fn with_exclusive(
        mut self,
        alone: impl Fn() -> Option<Box<dyn Send>> + Send + Sync + 'static,
    ) -> Self {
        self.exclusive = Some(Arc::new(alone));
        self
    }

    pub(crate) fn limit(&self) -> u64 {
        self.limit
    }

    /// A publication waits for the full file. A read or speculative walk
    /// can report contention to its caller without changing the index.
    pub(crate) fn for_publication(&self) -> Self {
        Self {
            wait: true,
            ..self.clone()
        }
    }

    pub(crate) fn analyze(
        &self,
        source: rift_syntax::SyntaxSource<'_>,
        cancelled: &(dyn Fn() -> bool + Sync),
        tree: &mut HeldTree,
        mut analyze: impl FnMut(&mut HeldTree) -> Result<SyntaxDocument, RiftError>,
    ) -> Result<SyntaxDocument, RiftError> {
        const RETRIES: usize = 24;
        let bytes = u64::try_from(source.text.len()).unwrap_or(u64::MAX);
        let mut required = parser_allowance(source.text);
        let mut delay = 0;
        let mut retries = 0;
        let mut exclusive = None;
        loop {
            crate::workspace::check_cancelled(cancelled)?;
            if required > self.limit() {
                *tree = HeldTree::default();
                let error = errors::core::server_memory_limit().error();
                if self.wait {
                    return errors::index::workspace_syntax()
                        .path(source.path)
                        .cause(error)
                        .fail();
                }
                return Err(error);
            }
            let result = self.attempt(
                bytes,
                cancelled,
                tree,
                &mut analyze,
                &mut required,
                exclusive,
            );
            if !self.wait
                || !result
                    .as_ref()
                    .is_err_and(|e| e.slug() == errors::core::server_memory_limit::SLUG)
            {
                return result;
            }
            // Never wait with a partial tree or any reservation. Two parses
            // growing at once must each be able to give the other room.
            *tree = HeldTree::default();
            crate::workspace::check_cancelled(cancelled)?;
            if required > self.limit() {
                continue;
            }
            // Recheck once after eviction even when this is the only worker.
            if retries == RETRIES || (exclusive.is_none() && retries > 0 && !(self.competing)()) {
                if exclusive.is_none() && self.exclusive.is_some() {
                    // Another file may still be parsing. Wait for its turn to
                    // end with the same cancellation checks and retry bound.
                    exclusive = self.exclusive.as_deref();
                    retries = 0;
                    delay = 0;
                    continue;
                }
                rift_tracing::warn!(
                    component = "index",
                    operation = "index.analyze_edited",
                    path = source.path.as_str(),
                    required,
                    retries,
                    "parser memory is busy, retry publication later"
                );
                return result;
            }
            retries += 1;
            if delay != 0 {
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
            delay = (delay * 2).clamp(5, 100);
            rift_tracing::forget_memory_sample();
        }
    }

    fn attempt(
        &self,
        bytes: u64,
        cancelled: &(dyn Fn() -> bool + Sync),
        tree: &mut HeldTree,
        analyze: impl FnOnce(&mut HeldTree) -> Result<SyntaxDocument, RiftError>,
        required: &mut u64,
        exclusive: Option<&Exclusive>,
    ) -> Result<SyntaxDocument, RiftError> {
        let mut charged = *required;
        let reserve = |amount| {
            (self.reserve)(amount).ok_or_else(|| errors::core::server_memory_limit().error())
        };
        let mut guards = vec![if let Some(alone) = exclusive {
            charged = self.limit();
            alone().ok_or_else(|| errors::core::server_memory_limit().error())?
        } else {
            reserve(charged)?
        }];
        let mut cover = |needed: u64| -> Result<(), RiftError> {
            *required = (*required).max(needed);
            if needed > self.limit() {
                return errors::core::server_memory_limit().fail();
            }
            if needed > charged {
                guards.push(reserve(needed - charged)?);
                charged = needed;
            } else if exclusive.is_none() {
                // A zero-byte reservation rechecks live plus outstanding bytes.
                drop(reserve(0)?);
            }
            Ok(())
        };

        // Providers can re-enter other providers synchronously. Keep the borrowed
        // cancellation predicate on a scoped thread and relay bounded checkpoints.
        let result = std::thread::scope(|scope| {
            let (send, receive) = std::sync::mpsc::sync_channel(0);
            let (reply, answer) = std::sync::mpsc::sync_channel(0);
            let check = &mut cover;
            scope.spawn(move || {
                while let Ok(stage) = receive.recv() {
                    let result = crate::workspace::check_cancelled(cancelled).and_then(|()| {
                        if let SyntaxProgress::Parsed(nodes) = stage {
                            let nodes = u64::try_from(nodes).unwrap_or(u64::MAX);
                            check(
                                nodes
                                    .saturating_mul(256)
                                    .saturating_add(bytes.saturating_mul(2)),
                            )?;
                        } else if matches!(stage, SyntaxProgress::Parsing | SyntaxProgress::Walking)
                        {
                            check(0)?;
                        }
                        Ok(())
                    });
                    if reply.send(result).is_err() {
                        break;
                    }
                }
            });
            let mut steps = 0_usize;
            rift_syntax::with_syntax_work(
                move |stage| {
                    steps += 1;
                    if !matches!(stage, SyntaxProgress::Parsed(_))
                        && !steps.is_multiple_of(16)
                        && steps != 1
                    {
                        return Ok(());
                    }
                    send.send(stage)
                        .map_err(|_| errors::index::workspace_cancelled().error())?;
                    answer
                        .recv()
                        .map_err(|_| errors::index::workspace_cancelled().error())?
                },
                || analyze(tree),
            )
        });
        crate::workspace::check_cancelled(cancelled)?;
        let actual = tree
            .source_bytes()
            .saturating_add(tree.tree_bytes())
            .saturating_add(tree.row_bytes())
            .saturating_add(result.as_ref().map_or(0, SyntaxDocument::row_bytes));
        rift_tracing::forget_memory_sample();
        cover(u64::try_from(actual).unwrap_or(u64::MAX))?;
        cover(0)?;
        result
    }
}

/// Estimate token density in evenly spaced windows before allocating a tree.
/// A run of padding needs source storage but very few subtrees. Punctuation
/// and word starts in generated tables each stand for a possible parser node.
pub(crate) fn parser_allowance(source: &str) -> u64 {
    let source = source.as_bytes();
    let mut sampled = 0_u64;
    let mut tokens = 0_u64;
    for window in source.chunks(source.len().div_ceil(16).max(1)) {
        let mut word = false;
        for &byte in window.iter().take(4096) {
            let in_word = byte.is_ascii_alphanumeric() || byte == b'_';
            tokens += u64::from((in_word && !word) || (!in_word && !byte.is_ascii_whitespace()));
            word = in_word;
            sampled += 1;
        }
    }
    let bytes = u64::try_from(source.len()).unwrap_or(u64::MAX);
    let nodes = bytes.saturating_mul(tokens).div_ceil(sampled.max(1));
    bytes
        .saturating_mul(2)
        .saturating_add(nodes.saturating_mul(128))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_syntax::{SyntaxLimits, SyntaxSource, registry};

    #[test]
    fn parser_reserves_more_for_dense_sources_and_rechecks_after_parsing() {
        let dense = "0,".repeat(10_000);
        let sparse = " ".repeat(dense.len());
        assert!(parser_allowance(&dense) > 32 * parser_allowance(&sparse));
        let path = rift_core::ProjectPath::new("source.rs").expect("path");
        let text = "fn kept() {}";
        let requested = Arc::new(AtomicU64::default());
        let counter = Arc::clone(&requested);
        let memory = SyntaxMemory::new(1 << 30, move |bytes| {
            counter.fetch_add(bytes, Ordering::Relaxed);
            (bytes > 0).then(|| Box::new(()) as Box<dyn Send>)
        });
        let mut tree = HeldTree::default();
        let result = memory.analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: None,
            },
            &|| false,
            &mut tree,
            |tree| {
                registry::provider_for_extension("rs")
                    .expect("Rust")
                    .analyze_held(
                        SyntaxSource {
                            path: &path,
                            text,
                            identity: None,
                        },
                        SyntaxLimits::DEFAULT.for_index(),
                        tree,
                    )
            },
        );
        assert!(requested.load(Ordering::Relaxed) >= parser_allowance(text));
        assert_eq!(
            result.expect_err("recheck failed").slug(),
            errors::core::server_memory_limit::SLUG
        );
    }
}
