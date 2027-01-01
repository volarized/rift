//! The parse trees of the large files edited last, and of large files not edited yet.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rift_core::ProjectPath;
use rift_syntax::{HeldTree, SyntaxProvider};

/// Source bytes from which a file's tree is kept between two edits. A tree takes many times
/// the bytes of its source, which a smaller file does not repay in parse time.
pub(crate) const HELD_FILE_BYTES_MIN: usize = 256 << 10;

/// From this size keep the tree on the initial parse instead of parsing again at idle.
pub(crate) const HELD_ON_BUILD_BYTES_MIN: usize = 1 << 20;

/// The retained source, estimated tree and measured walk bytes.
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
    trees: AtomicU64,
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
                observation.observe(["HeldTrees"], size.trees.load(Ordering::Relaxed));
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
        self.size
            .trees
            .store(total(|file| file.tree.tree_bytes()), Ordering::Relaxed);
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
    ahead: bool,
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

    /// Keep recently edited files first in priority. Drop older rows before trees.
    pub(crate) fn hold(
        &mut self,
        path: &ProjectPath,
        provider: &dyn SyntaxProvider,
        limit: u64,
        tree: HeldTree,
    ) {
        let file = FileTree::new(path, provider, tree);
        if file.tree.is_empty() || file.charge() > limit {
            return;
        }
        drop(self.take(path, provider));
        self.0.push(file);
        let trees = self.0.iter().map(FileTree::tree_charge).sum::<u64>();
        drop_rows(
            &mut self.0,
            usize::try_from(limit.saturating_sub(trees)).unwrap_or(usize::MAX),
        );
        let mut total = self.total();
        while total > limit {
            total -= self.0.remove(0).charge();
        }
    }

    /// Reclaim speculative parses across the server before building a large graph.
    pub(crate) fn release_ahead(&mut self) {
        self.0.retain(|file| !file.ahead);
    }

    pub(crate) fn total(&self) -> u64 {
        self.0.iter().map(FileTree::charge).sum()
    }

    pub(crate) fn contains(&self, path: &ProjectPath, provider: &dyn SyntaxProvider) -> bool {
        self.0
            .iter()
            .any(|file| file.provider == address(provider) && file.path == *path)
    }

    /// An idle parse can take free space only.
    pub(crate) fn hold_ahead(
        &mut self,
        path: &ProjectPath,
        provider: &dyn SyntaxProvider,
        limit: u64,
        tree: HeldTree,
    ) -> bool {
        if tree.is_empty() || self.contains(path, provider) {
            return false;
        }
        let file = FileTree::new(path, provider, tree);
        if self.total().saturating_add(file.charge()) > limit {
            return false;
        }
        self.0.insert(
            0,
            FileTree {
                ahead: true,
                ..file
            },
        );
        true
    }
}

impl FileTree {
    fn new(path: &ProjectPath, provider: &dyn SyntaxProvider, tree: HeldTree) -> Self {
        Self {
            path: path.clone(),
            provider: address(provider),
            bytes: tree.source_bytes(),
            row_bytes: tree.row_bytes(),
            ahead: false,
            tree,
        }
    }

    fn tree_charge(&self) -> u64 {
        u64::try_from(self.bytes.saturating_add(self.tree.tree_bytes())).unwrap_or(u64::MAX)
    }

    fn charge(&self) -> u64 {
        self.tree_charge()
            .saturating_add(u64::try_from(self.row_bytes).unwrap_or(u64::MAX))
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
            held.hold(&path, provider, u64::MAX, tree);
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
        let one = FileTree::new(&first, provider, tree(&first, provider));
        let limit = one.tree_charge() * 2 + u64::try_from(one.row_bytes).expect("rows");
        let mut held = HeldTrees::default();
        for path in [&first, &second, &first, &third] {
            held.hold(path, provider, limit, tree(path, provider));
        }
        assert!(held.take(&second, provider).is_empty());
        assert!(!held.take(&first, provider).is_empty());
        assert!(!held.take(&third, provider).is_empty());
        assert!(held.take(&third, provider).is_empty());
        held.hold(&second, provider, one.charge() - 1, tree(&second, provider));
        assert!(held.take(&second, provider).is_empty());
    }

    #[test]
    fn a_failed_parse_charges_the_original_source() {
        let provider = registry::provider_for_extension("rs").expect("Rust");
        let path = ProjectPath::new("source.rs").expect("path");
        let mut held = HeldTree::default();
        let original = format!("//{}\nfn kept() {{}}", "x".repeat(5 << 20));
        for text in [original.as_str(), "fn broken("] {
            provider
                .analyze_held(
                    SyntaxSource {
                        path: &path,
                        text,
                        identity: None,
                    },
                    SyntaxLimits::DEFAULT.for_index(),
                    &mut held,
                )
                .expect("document");
        }
        let file = FileTree::new(&path, provider, held);
        assert_eq!(file.bytes, original.len());
        assert!(file.charge() > u64::try_from(original.len()).expect("bytes"));
    }

    /// A tree made ahead takes free room alone, and gives it up before any edited file does.
    #[test]
    fn a_tree_made_ahead_drops_none_and_goes_first() {
        let provider = registry::provider_for_extension("rs").expect("the Rust provider");
        let [first, second, third] =
            ["first.rs", "second.rs", "third.rs"].map(|path| ProjectPath::new(path).expect("path"));
        let sample = FileTree::new(&first, provider, tree(&first, provider));
        let one = sample.charge();
        let limit = one * 2;
        let mut held = HeldTrees::default();
        let ahead = |held: &mut HeldTrees, path: &ProjectPath, budget| {
            held.hold_ahead(path, provider, budget, tree(path, provider))
        };
        assert!(!ahead(&mut held, &first, one - 1));
        assert!(ahead(&mut held, &first, one));
        assert!(!held.take(&first, provider).is_empty());
        held.hold(&first, provider, limit, tree(&first, provider));
        assert!(
            !ahead(&mut held, &first, limit),
            "an edited file keeps its tree"
        );
        assert!(!ahead(&mut held, &second, limit - 1), "no room");
        assert!(ahead(&mut held, &second, limit));
        assert!(!ahead(&mut held, &third, limit), "no room is left");

        held.hold(
            &third,
            provider,
            one + sample.tree_charge(),
            tree(&third, provider),
        );
        assert!(held.take(&second, provider).is_empty());
        assert!(!held.take(&first, provider).is_empty());
        assert!(!held.take(&third, provider).is_empty());
    }
}
