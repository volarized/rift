//! Declarations a lookup remembers.

use rift_core::ProjectPath;

use super::{Index, Target};

/// A declaration by its file and its place among the symbols of that file. `Work` holds no
/// borrow of the sources, so it can keep this and not a [`Target`].
#[derive(Clone, Debug)]
pub(super) struct KeptTarget {
    path: ProjectPath,
    place: usize,
}

impl Target<'_> {
    pub(super) fn kept(self) -> Option<KeptTarget> {
        Some(KeptTarget {
            path: self.file.path.clone(),
            place: self.file.facts.symbols().element_offset(self.symbol)?,
        })
    }
}

impl<'source> Index<'source> {
    pub(super) fn kept_target(&self, kept: &KeptTarget) -> Option<Target<'source>> {
        let file = self.files.names(kept.path.as_str())?.document;
        let target = Target {
            file,
            symbol: file.facts.symbols().get(kept.place)?,
        };
        self.files.declaring(target).map(|_| target)
    }
}
