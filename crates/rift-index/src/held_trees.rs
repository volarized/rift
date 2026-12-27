//! The parse trees of the large files edited last.

use rift_core::ProjectPath;
use rift_syntax::{HeldTree, SyntaxProvider};

/// Source bytes from which a file's tree is kept between two edits. A tree takes many times
/// the bytes of its source, which a smaller file does not repay in parse time.
pub(crate) const HELD_FILE_BYTES_MIN: usize = 256 << 10;

/// Source bytes of all files whose trees are kept together. The file edited last keeps its
/// tree at any size.
const HELD_BYTES_MAX: usize = 4 << 20;

/// Trees of edited files, the file edited last at the end.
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
        self.0.push(FileTree {
            path: path.clone(),
            provider: address(provider),
            bytes,
            tree,
        });
        let mut total = self.0.iter().map(|held| held.bytes).sum::<usize>();
        while total > HELD_BYTES_MAX && self.0.len() > 1 {
            total -= self.0.remove(0).bytes;
        }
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
}
