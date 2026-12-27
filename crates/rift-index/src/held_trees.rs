//! The parse trees of the large files edited last, and of large files not edited yet.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rift_core::ProjectPath;
use rift_syntax::{HeldTree, SyntaxProvider};

/// Source bytes from which a file's tree is kept between two edits. A tree takes many times
/// the bytes of its source, which a smaller file does not repay in parse time.
pub(crate) const HELD_FILE_BYTES_MIN: usize = 256 << 10;

/// Source bytes up to which the tree of a file is made ahead of its first edit. A larger one
/// would take the room of several files, and is made at the first edit.
pub(crate) const HELD_AHEAD_FILE_BYTES_MAX: usize = 1 << 20;

/// Source bytes of all files whose trees are kept together. The file edited last keeps its
/// tree at any size.
const HELD_BYTES_MAX: usize = 4 << 20;

/// Bytes of the rows all held files keep together to walk their next text. A walk without them
/// still reads the held tree, so the rows of a file go before its tree. The file edited last
/// keeps its rows at any size.
const HELD_ROW_BYTES_MAX: usize = 64 << 20;

/// `cache.held.size`: bytes the held files keep between two edits, as source text and as the
/// rows of their walks. The memory of the parse trees themselves has no reading.
static HELD_SIZE: rift_tracing::ObservableUpDownCounter<1> =
    rift_tracing::ObservableUpDownCounter::declare(
        crate::database_thread::SCOPE,
        "cache.held.size",
        "By",
        &["cache.name"],
    );

/// What the last finished edit left held.
#[derive(Debug, Default)]
struct HeldSize {
    source: AtomicU64,
    rows: AtomicU64,
}

/// Keeps the sizes of one server's held files reported while it lives.
#[derive(Debug, Clone)]
pub(crate) struct HeldSizeReading {
    size: Arc<HeldSize>,
    _reading: Option<Arc<rift_tracing::ObservationGuard>>,
}

impl Default for HeldSizeReading {
    fn default() -> Self {
        let size = Arc::new(HeldSize::default());
        let observed = Arc::downgrade(&size);
        let reading = HELD_SIZE.observe(move |observation| {
            if let Some(size) = observed.upgrade() {
                observation.observe(["HeldSources"], size.source.load(Ordering::Relaxed));
                observation.observe(["HeldRows"], size.rows.load(Ordering::Relaxed));
            }
        });
        Self {
            size,
            _reading: reading.map(Arc::new),
        }
    }
}

impl HeldSizeReading {
    pub(crate) fn record(&self, held: &HeldTrees) {
        let total = |bytes: fn(&FileTree) -> usize| {
            u64::try_from(held.0.iter().map(bytes).sum::<usize>()).unwrap_or(u64::MAX)
        };
        let source = total(|file| file.bytes);
        let rows = total(|file| file.row_bytes);
        self.size.source.store(source, Ordering::Relaxed);
        self.size.rows.store(rows, Ordering::Relaxed);
    }
}

/// Trees of edited files, the file edited last at the end. Before them stand the trees made
/// ahead of a first edit, which go first when room is needed. All worktrees and projects of a
/// server share one value, so its limits hold for the whole server.
///
/// A tree is found by path and provider alone. It answers for any later text of the path, in
/// any checkout, because the edit is read from the two texts.
#[derive(Debug, Default)]
pub(crate) struct HeldTrees(Vec<FileTree>);

#[derive(Debug)]
struct FileTree {
    path: ProjectPath,
    /// The address of the registered provider that parsed the file.
    provider: usize,
    bytes: usize,
    row_bytes: usize,
    tree: HeldTree,
}

impl HeldTrees {
    /// Takes the tree of `path` out, or an empty one. Another build that edits the same path
    /// meanwhile parses it whole.
    pub(crate) fn take(&mut self, path: &ProjectPath, provider: &dyn SyntaxProvider) -> HeldTree {
        let provider = address(provider);
        self.0
            .iter()
            .position(|held| held.provider == provider && held.path == *path)
            .map_or_else(HeldTree::default, |index| self.0.remove(index).tree)
    }

    /// Holds the tree of a file of `bytes` as the last one, and drops the files edited longest
    /// ago while all together exceed `HELD_BYTES_MAX`.
    pub(crate) fn hold(
        &mut self,
        path: &ProjectPath,
        provider: &dyn SyntaxProvider,
        bytes: usize,
        tree: HeldTree,
    ) {
        if tree.is_empty() {
            return;
        }
        drop(self.take(path, provider));
        self.0.push(FileTree::new(path, provider, bytes, tree));
        drop_rows(&mut self.0, HELD_ROW_BYTES_MAX);
        let mut total = self.0.iter().map(|held| held.bytes).sum::<usize>();
        while total > HELD_BYTES_MAX && self.0.len() > 1 {
            total -= self.0.remove(0).bytes;
        }
    }

    /// Whether [`Self::hold_ahead`] would hold a tree of `path`: none is held yet, and it fits
    /// beside all others.
    pub(crate) fn has_room(
        &self,
        path: &ProjectPath,
        provider: &dyn SyntaxProvider,
        bytes: usize,
    ) -> bool {
        let provider = address(provider);
        let mut total = bytes;
        for held in &self.0 {
            if held.provider == provider && held.path == *path {
                return false;
            }
            total += held.bytes;
        }
        total <= HELD_BYTES_MAX
    }

    /// Holds the tree of a file nobody edited yet, as the first one to go. It replaces and
    /// drops no other tree. Answers whether it is held.
    pub(crate) fn hold_ahead(
        &mut self,
        path: &ProjectPath,
        provider: &dyn SyntaxProvider,
        bytes: usize,
        mut tree: HeldTree,
    ) -> bool {
        if tree.is_empty() || !self.has_room(path, provider, bytes) {
            return false;
        }
        let rows = self.0.iter().map(|held| held.row_bytes).sum::<usize>();
        if rows + tree.row_bytes() > HELD_ROW_BYTES_MAX {
            tree.drop_rows();
        }
        let ahead = FileTree::new(path, provider, bytes, tree);
        self.0.insert(0, ahead);
        true
    }
}

impl FileTree {
    fn new(
        path: &ProjectPath,
        provider: &dyn SyntaxProvider,
        bytes: usize,
        tree: HeldTree,
    ) -> Self {
        Self {
            path: path.clone(),
            provider: address(provider),
            bytes,
            row_bytes: tree.row_bytes(),
            tree,
        }
    }
}

/// Drops the rows of the files edited longest ago while all together exceed `maximum`.
fn drop_rows(files: &mut [FileTree], maximum: usize) {
    let mut total = files.iter().map(|held| held.row_bytes).sum::<usize>();
    let Some((_, before)) = files.split_last_mut() else {
        return;
    };
    for held in before {
        if total <= maximum {
            return;
        }
        total -= std::mem::take(&mut held.row_bytes);
        held.tree.drop_rows();
    }
}

fn address(provider: &dyn SyntaxProvider) -> usize {
    std::ptr::from_ref(provider).cast::<()>() as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_syntax::{SyntaxLimits, SyntaxSource, registry};

    fn tree(path: &ProjectPath, provider: &dyn SyntaxProvider) -> HeldTree {
        let mut held = HeldTree::default();
        let source = SyntaxSource {
            path,
            text: "fn held() {}\n",
            identity: None,
        };
        provider
            .analyze_held(source, SyntaxLimits::DEFAULT, &mut held)
            .expect("facts");
        held
    }

    #[test]
    fn the_file_edited_last_keeps_its_rows_and_every_file_its_tree() {
        let provider = registry::provider_for_extension("py").expect("the Python provider");
        let paths = ["first.py", "second.py", "third.py"].map(|path| {
            let path = ProjectPath::new(path).expect("path");
            let mut held = HeldTree::default();
            let source = SyntaxSource {
                path: &path,
                text: "def held():\n    return 1\n",
                identity: None,
            };
            provider
                .analyze_held(source, SyntaxLimits::DEFAULT, &mut held)
                .expect("facts");
            (path, held)
        });
        let mut held = HeldTrees::default();
        for (path, tree) in paths {
            held.hold(&path, provider, 1, tree);
        }
        let rows = held.0[0].row_bytes;
        assert!(rows > 0, "a walk keeps its rows");
        let kept = |held: &HeldTrees| {
            let trees = held.0.iter();
            trees
                .map(|held| (held.tree.is_empty(), held.tree.row_bytes() > 0))
                .collect::<Vec<_>>()
        };
        drop_rows(&mut held.0, 2 * rows);
        assert_eq!(kept(&held), [(false, false), (false, true), (false, true)]);
        drop_rows(&mut held.0, 0);
        assert_eq!(kept(&held), [(false, false), (false, false), (false, true)]);
    }

    #[test]
    fn the_files_edited_last_keep_their_trees() {
        let provider = registry::provider_for_extension("rs").expect("the Rust provider");
        let [first, second, third] =
            ["first.rs", "second.rs", "third.rs"].map(|path| ProjectPath::new(path).expect("path"));
        let half = HELD_BYTES_MAX / 2;
        let mut held = HeldTrees::default();
        for path in [&first, &second, &first, &third] {
            held.hold(path, provider, half, tree(path, provider));
        }
        assert!(held.take(&second, provider).is_empty());
        assert!(!held.take(&first, provider).is_empty());
        assert!(!held.take(&third, provider).is_empty());
        assert!(held.take(&third, provider).is_empty());
        held.hold(
            &second,
            provider,
            2 * HELD_BYTES_MAX,
            tree(&second, provider),
        );
        assert!(!held.take(&second, provider).is_empty());
    }

    /// A tree made ahead takes free room alone, and gives it up before any edited file does.
    #[test]
    fn a_tree_made_ahead_drops_none_and_goes_first() {
        let provider = registry::provider_for_extension("rs").expect("the Rust provider");
        let [first, second, third] =
            ["first.rs", "second.rs", "third.rs"].map(|path| ProjectPath::new(path).expect("path"));
        let half = HELD_BYTES_MAX / 2;
        let mut held = HeldTrees::default();
        let ahead = |held: &mut HeldTrees, path: &ProjectPath, bytes: usize| {
            held.hold_ahead(path, provider, bytes, tree(path, provider))
        };
        held.hold(&first, provider, half, tree(&first, provider));
        assert!(
            !ahead(&mut held, &first, 1),
            "an edited file keeps its tree"
        );
        assert!(!ahead(&mut held, &second, half + 1), "no room");
        assert!(ahead(&mut held, &second, half));
        assert!(!ahead(&mut held, &third, 1), "no room is left");

        held.hold(&third, provider, half, tree(&third, provider));
        assert!(held.take(&second, provider).is_empty());
        assert!(!held.take(&first, provider).is_empty());
        assert!(!held.take(&third, provider).is_empty());
    }
}
