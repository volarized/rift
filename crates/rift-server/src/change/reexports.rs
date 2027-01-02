//! The names a module offers without declaring them, as its re-exports write them.
//!
//! A name is compared by what is written, not by the declaration it leads to: that one can lie
//! in a file the comparison does not read. The address is the one the graph holds, where the
//! compared files are enough to resolve the name.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::{Contribution, PortableSymbolFacts, ProjectPath};
use rift_error::RiftError;
use rift_index::IndexedFile;
use rift_protocol::change::{ChangeIdentity, ChangeKind, ContributionChange};
use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::{ExactKind, MatchedField, SearchHit, SymbolKind};
use rift_syntax::{
    ByteRange, RustKeyword, ScopeRange, StaticBindingKind, StaticRustUse, SyntaxExportBinding,
    SyntaxExportKind,
};

use super::{Side, SideRows, go_on};
use crate::file_lines::OrderedLines;
use crate::search::{HitPayloads, build_name_hit};

/// The name of everything a module exports, as `export * as names` offers it.
const EVERY_NAME: &str = "*";
/// The name of the default export.
const DEFAULT_NAME: &str = "default";
/// The visibility of a name that an export statement offers.
const PUBLIC: &str = "public";
const RUST_PATH_SEPARATOR: &str = "::";

/// The addresses the graph holds for re-exported names: by file and name, each with the range
/// of its re-export.
#[derive(Default)]
pub(super) struct NameAddresses(BTreeMap<(ProjectPath, String), Vec<(ByteRange, SymbolAddress)>>);

impl NameAddresses {
    /// Whether `member` is a re-export the graph resolved. It declares nothing in the file at
    /// `path`; its address `owner` is held for the name it offers.
    pub(super) fn note(
        &mut self,
        path: &ProjectPath,
        member: &Contribution,
        owner: Option<&SymbolAddress>,
    ) -> bool {
        let facts = member
            .facts()
            .filter(|facts| facts.symbol_kinds().contains(&SymbolKind::Alias));
        let (Some(facts), Some(source)) = (facts, member.source()) else {
            return false;
        };
        if let Some(owner) = owner {
            let range = ByteRange {
                start: source.range().start(),
                end: source.range().end(),
            };
            let name = (path.clone(), facts.name().to_owned());
            self.0.entry(name).or_default().push((range, owner.clone()));
        }
        true
    }

    fn of(&self, path: &ProjectPath, name: &str, range: ByteRange) -> Option<&SymbolAddress> {
        let held = self.0.get(&(path.clone(), name.to_owned()))?;
        held.iter()
            .find(|(place, _)| place.encloses(range) || range.encloses(*place))
            .map(|(_, address)| address)
    }
}

/// What a re-export writes about one name.
#[derive(Debug, PartialEq, Eq)]
struct Written<'a> {
    /// The module and the name there, or each name of a Rust path.
    target: Vec<&'a str>,
    visibility: &'a str,
    is_type: bool,
}

/// One name a module offers, with the statement that offers it.
#[derive(Debug)]
pub(super) struct OfferedName<'a> {
    file: &'a IndexedFile,
    written: WrittenName<'a>,
    identity: ChangeIdentity,
}

/// The names one side offers in the compared files.
#[derive(Default)]
struct Offered<'a> {
    names: Vec<OfferedName<'a>>,
    /// The modules a file offers every name of. Which names these are is not written.
    everything: BTreeSet<Everything<'a>>,
}

/// A file, the module it offers every name of, as [`Written::target`] spells it, and whether
/// it offers their types alone.
type Everything<'a> = (&'a ProjectPath, Vec<&'a str>, bool);

/// A file, and the inline module and the name it offers there. Rust can offer one name twice:
/// a type of one module, and a function of another.
type NameKey<'a> = (&'a ProjectPath, Option<&'a str>, &'a str);

/// One re-exported name as a file writes it.
#[derive(Debug)]
struct WrittenName<'a> {
    name: &'a str,
    /// The inline module that offers the name, when the file does not offer it itself.
    module: Option<&'a str>,
    written: Written<'a>,
    /// The statement, or the path inside a Rust `pub use`.
    range: ByteRange,
}

fn text(file: &IndexedFile, range: ByteRange) -> Option<&str> {
    let start = usize::try_from(range.start).ok()?;
    let end = usize::try_from(range.end).ok()?;
    file.source().get(start..end)
}

fn unquoted(text: &str) -> &str {
    text.trim_matches(['"', '\''])
}

/// What an import binds a name to.
#[derive(Debug, Clone, Copy)]
struct Imported<'a> {
    module: &'a str,
    /// The name in that module.
    original: &'a str,
    /// Whether the import takes the type of the name alone.
    is_type: bool,
}

/// The names `file` imports, each with what it is bound to.
fn imported(file: &IndexedFile) -> BTreeMap<&str, Imported<'_>> {
    let Some(facts) = file.syntax().static_facts() else {
        return BTreeMap::new();
    };
    let types = facts.type_imports().iter().collect::<BTreeSet<_>>();
    let named = facts.bindings().iter().filter_map(|binding| {
        let (module, original) = match binding.kind {
            StaticBindingKind::JavaScriptImport { module, export } => (
                module,
                match export {
                    Some(export) => text(file, export)?,
                    None => DEFAULT_NAME,
                },
            ),
            StaticBindingKind::JavaScriptEdgeNamespace { module } => (module, EVERY_NAME),
            _ => return None,
        };
        let imported = Imported {
            module: text(file, module)?,
            original: unquoted(original),
            is_type: types.contains(&binding.name),
        };
        Some((text(file, binding.name)?, imported))
    });
    named.collect()
}

/// The name `binding` offers of another module: the one it names, or the one an import of the
/// file names.
fn written_name<'a>(
    file: &'a IndexedFile,
    binding: &SyntaxExportBinding,
    imported: &BTreeMap<&'a str, Imported<'a>>,
) -> Option<WrittenName<'a>> {
    let name = match binding.exported {
        Some(exported) => unquoted(text(file, exported)?),
        // `export default name`
        None if binding.kind == SyntaxExportKind::Default => DEFAULT_NAME,
        None => return None,
    };
    let local = binding.local.and_then(|local| text(file, local));
    let of_module = |source, original| {
        Some(Imported {
            module: unquoted(text(file, source)?),
            original,
            is_type: false,
        })
    };
    let target = match (binding.kind, binding.source) {
        (SyntaxExportKind::Named, Some(source)) => of_module(source, unquoted(local?))?,
        (SyntaxExportKind::Namespace, Some(source)) => of_module(source, EVERY_NAME)?,
        (SyntaxExportKind::Named | SyntaxExportKind::Default, None) => *imported.get(local?)?,
        _ => return None,
    };
    Some(WrittenName {
        name,
        module: None,
        written: Written {
            target: vec![target.module, target.original],
            visibility: PUBLIC,
            is_type: binding.type_only || target.is_type,
        },
        range: binding.range,
    })
}

/// The names of the path that `imported` writes, without a last `self`.
fn rust_path<'a>(file: &'a IndexedFile, imported: &StaticRustUse) -> Option<Vec<&'a str>> {
    let parts = imported.path.iter().map(|&range| text(file, range));
    let parts = parts.collect::<Option<Vec<_>>>()?;
    let mut names = parts
        .iter()
        .flat_map(|part| part.split(RUST_PATH_SEPARATOR))
        .map(str::trim)
        .collect::<Vec<_>>();
    if names.len() > 1
        && names
            .last()
            .is_some_and(|name| RustKeyword::SelfValue.matches(name))
    {
        names.pop();
    }
    Some(names)
}

/// The qualified name of the inline module of `file` that `scope` is the body of.
fn inline_module(file: &IndexedFile, scope: ScopeRange) -> Option<&str> {
    let ScopeRange::Inner(body) = scope else {
        return None;
    };
    let symbols = file.syntax().symbols().iter();
    symbols
        .filter(|symbol| symbol.range.encloses(body))
        .min_by_key(|symbol| symbol.range.end - symbol.range.start)
        .map(|symbol| symbol.qualified_name.as_str())
}

impl<'a> Offered<'a> {
    /// Reads the re-exports of the compared files of `side`, addressed by `addresses`.
    /// `cancelled` is asked before each file and each name.
    fn read(
        side: &'a Side<'_>,
        addresses: &NameAddresses,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, RiftError> {
        let mut offered = Self::default();
        let mut lines = OrderedLines::default();
        for file in side.files() {
            go_on(cancelled)?;
            let mut written = offered.exported(file);
            written.extend(offered.used(file));
            written.sort_by_key(|written| written.range.start);
            for written in written {
                go_on(cancelled)?;
                let name = side.offered_name(file, written, addresses, &mut lines)?;
                offered.names.push(name);
            }
        }
        Ok(offered)
    }

    /// The names that the export statements of `file` offer of other modules.
    fn exported(&mut self, file: &'a IndexedFile) -> Vec<WrittenName<'a>> {
        let bindings = file.syntax().export_bindings().unwrap_or_default();
        // A name inside a namespace is offered by that namespace, not by the module.
        let bindings = bindings
            .iter()
            .filter(|binding| binding.container.is_none());
        let bindings = bindings.collect::<Vec<_>>();
        if bindings.is_empty() {
            return Vec::new();
        }
        let imported = imported(file);
        let mut names = Vec::new();
        for binding in bindings {
            if binding.kind == SyntaxExportKind::All {
                let module = binding.source.and_then(|source| text(file, source));
                let module =
                    module.map(|module| (file.path(), vec![unquoted(module)], binding.type_only));
                self.everything.extend(module);
            } else {
                names.extend(written_name(file, binding, &imported));
            }
        }
        names
    }

    /// The names that each Rust `use` of `file` with a visibility offers.
    fn used(&mut self, file: &'a IndexedFile) -> Vec<WrittenName<'a>> {
        let Some(facts) = file.syntax().static_facts() else {
            return Vec::new();
        };
        let bound = facts.bindings().iter().filter_map(|binding| {
            let StaticBindingKind::RustUse { path } = binding.kind else {
                return None;
            };
            Some(((path.start, path.end), text(file, binding.name)?))
        });
        let bound = bound.collect::<BTreeMap<_, _>>();
        let mut names = Vec::new();
        for imported in facts.rust_uses() {
            let visibility = imported
                .visibility
                .and_then(|range| text(file, range))
                .filter(|visibility| !RustKeyword::PubSelf.matches(visibility));
            let (Some(visibility), Some(target)) = (visibility, rust_path(file, imported)) else {
                continue;
            };
            if imported.glob {
                self.everything.insert((file.path(), target, false));
                continue;
            }
            let name = bound
                .get(&(imported.range.start, imported.range.end))
                .filter(|name| !RustKeyword::Placeholder.matches(name));
            names.extend(name.map(|&name| WrittenName {
                name,
                module: inline_module(file, imported.scope),
                written: Written {
                    target,
                    visibility,
                    is_type: false,
                },
                range: imported.range,
            }));
        }
        names
    }

    /// The names by their file, their module and their spelling, in the order of the file.
    fn by_name(names: Vec<OfferedName<'a>>) -> BTreeMap<NameKey<'a>, Vec<OfferedName<'a>>> {
        let mut keyed = BTreeMap::<_, Vec<_>>::new();
        for offered in names {
            let WrittenName { name, module, .. } = offered.written;
            let key = (offered.file.path(), module, name);
            keyed.entry(key).or_default().push(offered);
        }
        keyed
    }
}

impl Side<'_> {
    /// Whether the lines of the indexed `file` are those of the file in the checkout, which can
    /// hold other bytes than Git stores for it.
    fn keeps_lines(&self, file: &IndexedFile) -> bool {
        self.working
            .get(file.path().as_str())
            .is_none_or(|working| {
                working.as_ref().is_some_and(|working| {
                    working.text.lines().count() == file.source().lines().count()
                })
            })
    }

    fn offered_name<'a>(
        &self,
        file: &'a IndexedFile,
        written: WrittenName<'a>,
        addresses: &NameAddresses,
        lines: &mut OrderedLines,
    ) -> Result<OfferedName<'a>, RiftError> {
        let (path, range) = (file.path(), written.range);
        let source = self.selector.source(path.as_str())?;
        let identity = ChangeIdentity {
            fqdn: addresses.of(path, written.name, range).cloned(),
            source: source.with_range(file.original_range(crate::read::text_range(range)))?,
            line: self
                .keeps_lines(file)
                .then(|| lines.line(path.as_str(), file.source(), range.start)),
            binding: None,
        };
        Ok(OfferedName {
            file,
            written,
            identity,
        })
    }
}

/// One name that a module offers on one side alone, or takes from elsewhere on the other.
pub(super) struct NameChange<'a> {
    before: Option<OfferedName<'a>>,
    after: Option<OfferedName<'a>>,
    /// None while the other side could not be read.
    pub(super) kind: Option<ChangeKind>,
}

impl<'a> NameChange<'a> {
    fn shown(&self) -> Option<&OfferedName<'a>> {
        self.after.as_ref().or(self.before.as_ref())
    }

    /// The file and the position this change is listed at.
    pub(super) fn place(&self) -> Option<(&'a ProjectPath, u64)> {
        self.shown()
            .map(|offered| (offered.file.path(), offered.written.range.start))
    }

    /// The file and the range where each side writes the name.
    pub(super) fn ranges(&self) -> [Option<(&'a ProjectPath, ByteRange)>; 2] {
        [&self.before, &self.after].map(|side| {
            let offered = side.as_ref()?;
            Some((offered.file.path(), offered.written.range))
        })
    }

    pub(super) fn wire(&self) -> Option<ContributionChange> {
        Some(ContributionChange {
            submodule: None,
            unreadable_file: None,
            unreadable_folder: None,
            kind: self.kind?,
            before: self.before.as_ref().map(|name| name.identity.clone()),
            after: self.after.as_ref().map(|name| name.identity.clone()),
        })
    }

    /// The search hit of this change: the name, with the statement that offers it.
    pub(super) fn hit(&self, payloads: HitPayloads) -> Result<Option<SearchHit>, RiftError> {
        let (Some(offered), Some(change)) = (self.shown(), self.wire()) else {
            return Ok(None);
        };
        let WrittenName {
            name,
            range,
            written,
            ..
        } = &offered.written;
        let mut kinds = vec![SymbolKind::Alias];
        if [PUBLIC, RustKeyword::Pub.as_str()].contains(&written.visibility) {
            kinds.push(SymbolKind::Public);
        }
        let facts = PortableSymbolFacts::new(
            offered.file.syntax().language().clone(),
            *name,
            *name,
            ExactKind("export".to_owned()),
        )
        .kinds(kinds)
        .visibility(written.visibility);
        let mut hit = build_name_hit(
            &facts,
            offered.identity.fqdn.clone(),
            (offered.file, *range),
            vec![MatchedField::Change],
            payloads,
        )?;
        hit.line = offered.identity.line;
        hit.change = Some(change);
        Ok(Some(hit))
    }
}

/// The same name on both sides, or a name of one side alone.
type OfferedPair<'a> = (Option<OfferedName<'a>>, Option<OfferedName<'a>>);

/// Pairs the names that two sides offer under one key: first those that are written alike, so
/// that their order means nothing, and then the others as they follow each other.
fn paired<'a>(
    mut before: Vec<OfferedName<'a>>,
    after: Vec<OfferedName<'a>>,
) -> Vec<OfferedPair<'a>> {
    let mut edited = Vec::new();
    for name in after {
        let mut held = before.iter();
        let same = held.position(|held| held.written.written == name.written.written);
        if let Some(same) = same {
            before.remove(same);
        } else {
            edited.push(name);
        }
    }
    let mut before = before.into_iter();
    let mut pairs = Vec::new();
    for name in edited {
        pairs.push((before.next(), Some(name)));
    }
    pairs.extend(before.map(|name| (Some(name), None)));
    pairs
}

/// The names of both sides that differ. Of two repositories no name is the same.
/// `cancelled` is asked at each name.
pub(super) fn changed<'a>(
    before: (&'a Side<'_>, &SideRows<'_>),
    after: (&'a Side<'_>, &SideRows<'_>),
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<NameChange<'a>>, RiftError> {
    let earlier = Offered::read(before.0, &before.1.addresses, cancelled)?;
    let now = Offered::read(after.0, &after.1.addresses, cancelled)?;
    warn_everything(&earlier.everything, &now.everything);
    let same_repository = before.0.repository == after.0.repository;
    let mut earlier = Offered::by_name(earlier.names);
    let mut changes = Vec::new();
    for (key, names) in Offered::by_name(now.names) {
        go_on(cancelled)?;
        let held = same_repository.then(|| earlier.remove(&key)).flatten();
        for (mut held, mut name) in paired(held.unwrap_or_default(), names) {
            if let (Some(held), Some(name)) = (&mut held, &mut name) {
                share_address(held, name);
            }
            let kind = match (&held, &name) {
                (Some(_), Some(_)) => Some(ChangeKind::Modified),
                (Some(_), None) => removed(after, key.0),
                (None, _) => {
                    let is_known = before.0.covers(key.0, &before.1.coverage);
                    is_known.then_some(ChangeKind::Added)
                }
            };
            changes.push(NameChange {
                before: held,
                after: name,
                kind,
            });
        }
    }
    for ((path, ..), names) in earlier {
        go_on(cancelled)?;
        let kind = removed(after, path);
        changes.extend(names.into_iter().map(|name| NameChange {
            before: Some(name),
            after: None,
            kind,
        }));
    }
    Ok(changes)
}

/// The change of a name that `after` does not offer in the file at `path`, when that side is
/// known.
fn removed(after: (&Side<'_>, &SideRows<'_>), path: &ProjectPath) -> Option<ChangeKind> {
    let is_known = after.0.covers(path, &after.1.coverage);
    is_known.then_some(ChangeKind::Removed)
}

/// Both sides offer the name in one file, and one of them may not resolve it: it takes the
/// address of the other.
fn share_address(before: &mut OfferedName<'_>, after: &mut OfferedName<'_>) {
    let (before, after) = (&mut before.identity.fqdn, &mut after.identity.fqdn);
    if after.is_none() {
        after.clone_from(before);
    } else if before.is_none() {
        before.clone_from(after);
    }
}

/// Names a file whose re-export of every name of a module came or went, or offers their types
/// alone on one side: the names themselves are not listed.
fn warn_everything(before: &BTreeSet<Everything<'_>>, after: &BTreeSet<Everything<'_>>) {
    let files = before
        .symmetric_difference(after)
        .map(|(path, ..)| *path)
        .collect::<BTreeSet<_>>();
    if let Some(example) = files.first() {
        rift_tracing::warn!(
            component = "change",
            operation = "change.reexports",
            files = files.len(),
            example = example.as_str(),
            "a changed re-export of every name of a module is not listed by name"
        );
    }
}
