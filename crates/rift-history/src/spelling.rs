//! Finds stored files by the paths Rift serves them under.
//!
//! Git keeps the bytes of a file name. The same name can be stored in composed and in
//! decomposed Unicode, and Rift serves both under the composed path.

use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap, btree_map, hash_map};
use std::path::Path;

use gix::ObjectId;
use gix::index::entry::{Flags, Mode, Stage};
use gix::objs::tree::{EntryKind, EntryMode};
use rift_core::{composed, decomposed};

use crate::repository::strip_workspace_prefix;
use crate::working::repository_path;

/// The composed form of `stored`, or `None` when it is in that form.
///
/// A few single characters stand for an ASCII one. A name that holds one is no spelling of the
/// ASCII name: it stays as it is, and no project path spells it.
#[must_use]
pub fn served_form(stored: &str) -> Option<String> {
    composed(stored).filter(|served| {
        let mut names = served.split('/').zip(stored.split('/'));
        names.all(|(served, stored)| served == stored || !served.is_ascii())
    })
}

/// The folder of the workspace in its repository.
#[derive(Debug, Clone)]
pub(crate) struct WorkspaceFolder {
    /// Its path below the checkout as the file system spells it; empty for the checkout.
    stored: String,
    /// `stored` in composed Unicode, where the file system finds the folder by every spelling
    /// of its name. Elsewhere another spelling is another folder.
    served: Option<String>,
}

impl WorkspaceFolder {
    /// The folder at `root`, whose path below `checkout` is `stored`. The file system is asked
    /// for a second spelling only when the name has one.
    pub(crate) fn new(stored: &str, checkout: &Path, root: &Path) -> Self {
        let other = served_form(stored).or_else(|| decomposed(stored));
        let is_found = other.as_ref().is_some_and(|other| {
            std::fs::canonicalize(checkout.join(other)).is_ok_and(|found| found == root)
        });
        Self {
            stored: stored.to_owned(),
            served: is_found.then(|| served_form(stored).unwrap_or_else(|| stored.to_owned())),
        }
    }

    fn text(&self) -> &str {
        self.served.as_deref().unwrap_or(&self.stored)
    }

    /// Whether files of the workspace can be stored under more than one spelling of its folder.
    fn has_spellings(&self) -> bool {
        self.served.is_some()
    }

    /// Whether a file served at `path` of the workspace can be stored under another name.
    pub(crate) fn can_respell(&self, path: &str) -> bool {
        !path.is_ascii() || self.has_spellings()
    }

    /// The path in the repository of the workspace's `path`, in the spelling that answers
    /// before every other one.
    pub(crate) fn path_of(&self, path: &str) -> String {
        repository_path(self.text(), path)
    }

    /// The part of `stored`, a path in the repository, below this folder, or `None` for a path
    /// outside of it.
    pub(crate) fn below<'path>(&self, stored: &'path [u8]) -> Option<&'path [u8]> {
        if let Some(below) = strip_workspace_prefix(stored, self.stored.as_bytes()) {
            return Some(below);
        }
        let served = self.served.as_deref()?;
        let separators = stored.iter().enumerate().filter(|(_, byte)| **byte == b'/');
        let (end, _) = separators.take(self.stored.split('/').count()).last()?;
        let folder = std::str::from_utf8(&stored[..end]).ok()?;
        let is_same = served_form(folder).as_deref().unwrap_or(folder) == served;
        is_same.then(|| &stored[end + 1..])
    }

    /// The path in the workspace that `stored`, a path in the repository, is served at.
    pub(crate) fn served_path<'path>(&self, stored: &'path [u8]) -> Option<Cow<'path, str>> {
        let below = std::str::from_utf8(self.below(stored)?).ok()?;
        Some(served_form(below).map_or(Cow::Borrowed(below), Cow::Owned))
    }

    /// The name in the workspace behind `path`, which `stored` in the repository is served at.
    /// `None` where `stored` is that path in every letter.
    pub(crate) fn stored_name(&self, path: &str, stored: &[u8]) -> Option<Box<str>> {
        if stored.is_ascii() || stored == self.path_of(path).as_bytes() {
            return None;
        }
        let below = std::str::from_utf8(self.below(stored)?).ok()?;
        Some(below.into())
    }

    /// The names down to the workspace's `path`, as [`FolderNames::entries`] takes them: with
    /// every spelling of `path`, or with this one alone.
    pub(crate) fn names<'path>(
        &'path self,
        path: &'path str,
        is_any_spelling: bool,
    ) -> impl Iterator<Item = (&'path str, bool)> {
        let folders = self.text().split('/').filter(|name| !name.is_empty());
        let folders = folders.map(|name| (name, self.has_spellings()));
        folders.chain(path.split('/').map(move |name| (name, is_any_spelling)))
    }
}

/// One entry of a tree.
#[derive(Debug, Clone)]
pub(crate) struct StoredEntry {
    /// Its path from the tree a lookup began at.
    pub(crate) path: String,
    pub(crate) mode: EntryMode,
    pub(crate) id: ObjectId,
}

/// The entries of one folder by the names they are served under, each with its stored name.
type Names = HashMap<String, Vec<StoredEntry>>;

/// The names in the folders of Git trees. Each folder is read once for as long as this lives,
/// so the lookups of one comparison do not each go through a folder.
#[derive(Debug, Default)]
pub(crate) struct FolderNames(RefCell<HashMap<ObjectId, Names>>);

impl FolderNames {
    /// The entries of `tree` at the path `names` spells, in the order Git holds them. A name
    /// comes with whether every spelling of it counts. One that is not composed is no path
    /// Rift serves, and stands for itself alone.
    pub(crate) fn entries<'names>(
        &self,
        repository: &gix::Repository,
        tree: ObjectId,
        names: impl Iterator<Item = (&'names str, bool)>,
    ) -> gix::Result<Vec<StoredEntry>> {
        self.walk_with(repository, tree, names, false)
    }

    /// Like `entries`, retaining a non-folder where descent stopped.
    pub(crate) fn walk<'names>(
        &self,
        repository: &gix::Repository,
        tree: ObjectId,
        names: impl Iterator<Item = (&'names str, bool)>,
    ) -> gix::Result<Vec<StoredEntry>> {
        self.walk_with(repository, tree, names, true)
    }

    fn walk_with<'names>(
        &self,
        repository: &gix::Repository,
        tree: ObjectId,
        names: impl Iterator<Item = (&'names str, bool)>,
        keep_stopped: bool,
    ) -> gix::Result<Vec<StoredEntry>> {
        let mut found = vec![StoredEntry {
            path: String::new(),
            mode: EntryKind::Tree.into(),
            id: tree,
        }];
        for (name, is_any_spelling) in names {
            let mut below = Vec::new();
            for folder in found.iter().filter(|entry| entry.mode.is_tree()) {
                self.read(repository, folder.id, |held| {
                    let entries = spelled(held, name, is_any_spelling);
                    below.extend(entries.map(|entry| StoredEntry {
                        path: repository_path(&folder.path, &entry.path),
                        ..*entry
                    }));
                })?;
            }
            if keep_stopped {
                below.extend(found.into_iter().filter(|entry| !entry.mode.is_tree()));
            }
            found = below;
        }
        Ok(found)
    }

    /// The names the entries of the folder `tree` are served under.
    pub(crate) fn served(
        &self,
        repository: &gix::Repository,
        tree: ObjectId,
    ) -> gix::Result<Vec<String>> {
        self.read(repository, tree, |held| held.keys().cloned().collect())
    }

    fn read<T>(
        &self,
        repository: &gix::Repository,
        folder: ObjectId,
        take: impl FnOnce(&Names) -> T,
    ) -> gix::Result<T> {
        let mut folders = self.0.borrow_mut();
        let names: &Names = match folders.entry(folder) {
            hash_map::Entry::Occupied(held) => held.into_mut(),
            hash_map::Entry::Vacant(free) => free.insert(names_in(&repository.find_tree(folder)?)?),
        };
        Ok(take(names))
    }
}

/// The entries in `held` that `name` spells.
fn spelled<'held>(
    held: &'held Names,
    name: &str,
    is_any_spelling: bool,
) -> impl Iterator<Item = &'held StoredEntry> {
    let served = served_form(name);
    let is_any_spelling = is_any_spelling && served.is_none();
    let entries = held.get(served.as_deref().unwrap_or(name));
    let entries = entries.into_iter().flatten();
    entries.filter(move |entry| is_any_spelling || entry.path == name)
}

fn names_in(tree: &gix::Tree<'_>) -> gix::Result<Names> {
    let mut names = Names::new();
    for entry in tree.iter() {
        let entry = entry?;
        let Ok(stored) = std::str::from_utf8(entry.filename()) else {
            continue;
        };
        let served = served_form(stored).unwrap_or_else(|| stored.to_owned());
        names.entry(served).or_default().push(StoredEntry {
            path: stored.to_owned(),
            mode: entry.mode(),
            id: entry.object_id(),
        });
    }
    Ok(names)
}

/// The one of `entries`, all served at one path, that Rift serves there: a regular file, which
/// a listing names, before a folder or a submodule, and a link last. Among those of one kind
/// it is the one stored as `named`, and otherwise the first.
pub(crate) fn served_one(entries: Vec<StoredEntry>, named: &str) -> Option<StoredEntry> {
    entries.into_iter().min_by_key(|entry| {
        let is_other = !entry.mode.is_blob();
        (is_other, entry.mode.is_link(), entry.path != named)
    })
}

/// A file of an index that is stored under another name than the path it is served at.
#[derive(Debug)]
struct Respelled {
    stored: String,
    /// Whether a listing names it: a regular file without a conflict.
    is_listed: bool,
}

/// One captured Git index, and the files in it whose names are not composed.
#[derive(Debug)]
pub(crate) struct StagedFiles {
    pub(crate) index: gix::worktree::Index,
    /// By the path in the workspace. One pass over the index reads them, once a path that can
    /// have a second spelling names no regular file.
    respelled: OnceCell<BTreeMap<String, Respelled>>,
}

/// Whether `entry` is a regular file that a listing of its index names.
pub(crate) fn is_listed(entry: &gix::index::Entry) -> bool {
    matches!(entry.mode, Mode::FILE | Mode::FILE_EXECUTABLE)
        && entry.flags.stage() == Stage::Unconflicted
        && !entry.flags.contains(Flags::INTENT_TO_ADD)
}

impl StagedFiles {
    pub(crate) const fn new(index: gix::worktree::Index) -> Self {
        Self {
            index,
            respelled: OnceCell::new(),
        }
    }

    fn respelled(&self, workspace: &WorkspaceFolder) -> &BTreeMap<String, Respelled> {
        self.respelled.get_or_init(|| {
            let mut paths = BTreeMap::new();
            for entry in self.index.entries() {
                let stored = entry.path(&self.index);
                let Some(path) = workspace.served_path(stored) else {
                    continue;
                };
                if workspace.stored_name(&path, stored).is_none() {
                    continue;
                }
                let respelled = Respelled {
                    stored: stored.to_string(),
                    is_listed: is_listed(entry),
                };
                match paths.entry(path.into_owned()) {
                    btree_map::Entry::Vacant(free) => {
                        free.insert(respelled);
                    }
                    btree_map::Entry::Occupied(mut held) => {
                        let held: &mut Respelled = held.get_mut();
                        if respelled.is_listed && !held.is_listed {
                            *held = respelled;
                        }
                    }
                }
            }
            paths
        })
    }

    /// The path in the repository of the file served at `path` of the workspace whose name is
    /// another one: the first regular file, or else the first entry.
    pub(crate) fn stored_path(&self, workspace: &WorkspaceFolder, path: &str) -> Option<&str> {
        if !workspace.can_respell(path) {
            return None;
        }
        let respelled = self.respelled(workspace).get(path)?;
        Some(&respelled.stored)
    }

    /// The first names below `folder`, a path of the workspace that ends in a slash, of the
    /// files stored under another name.
    pub(crate) fn names_below<'names>(
        &'names self,
        workspace: &WorkspaceFolder,
        folder: &'names str,
    ) -> impl Iterator<Item = &'names str> + use<'names> {
        let can_respell = workspace.can_respell(folder);
        let below = can_respell.then(|| self.respelled(workspace).range(folder.to_owned()..));
        below
            .into_iter()
            .flatten()
            .map_while(move |(path, _)| path.strip_prefix(folder)?.split('/').next())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMPOSED: &str = "caf\u{e9}";
    const DECOMPOSED: &str = "cafe\u{301}";

    fn folder(stored: &str, served: Option<&str>) -> WorkspaceFolder {
        WorkspaceFolder {
            stored: stored.to_owned(),
            served: served.map(str::to_owned),
        }
    }

    /// Where the file system keeps two spellings of a folder apart, a project in one of them
    /// holds no file of the other. Where it does not, the project holds the files of both.
    #[test]
    fn a_workspace_folder_holds_the_files_of_the_spellings_the_file_system_finds_it_by() {
        let files = [format!("{COMPOSED}/a.rs"), format!("{DECOMPOSED}/a.rs")];
        let held = |workspace: &WorkspaceFolder| {
            files.each_ref().map(|file| {
                let path = workspace.served_path(file.as_bytes())?;
                let stored = workspace.stored_name(&path, file.as_bytes());
                Some((path.into_owned(), stored.is_some()))
            })
        };
        let own = Some(("a.rs".to_owned(), false));
        let other = Some(("a.rs".to_owned(), true));
        assert_eq!(held(&folder(COMPOSED, None)), [own.clone(), None]);
        assert_eq!(held(&folder(DECOMPOSED, None)), [None, own.clone()]);
        for stored in [COMPOSED, DECOMPOSED] {
            let both = folder(stored, Some(COMPOSED));
            assert_eq!(held(&both), [own.clone(), other.clone()], "{stored}");
        }
    }

    /// The Kelvin sign stands for the letter K. No answer gives one name for the other.
    #[test]
    fn a_name_composed_into_an_ascii_one_stays_as_it_is_stored() {
        assert_eq!(served_form("\u{212a}.rs"), None);
        assert_eq!(served_form("cafe\u{301}/\u{212a}.rs"), None);
        assert_eq!(served_form("\u{2126}.rs").as_deref(), Some("\u{3a9}.rs"));
    }
}
