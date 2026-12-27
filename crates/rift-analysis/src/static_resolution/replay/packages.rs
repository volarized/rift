//! What the ECMAScript passes read of the package manifests and compiler options, and the
//! steps an edit of these gives another answer.
//!
//! Every publication reads the manifests into a [`JavaScriptContext`], which stays beside its
//! results. A step reads it only through lookups that record a [`PackageQuestion`]. After an
//! edit of a manifest each asked question is put to the earlier and to the current context,
//! and only the steps with a differing answer run again. The time goes with the number of
//! distinct questions, not with the number of files.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::super::Work;
use super::super::external::NpmPackages;
use super::super::javascript::ModuleContext;
use super::answers::each_part;
use super::askers::{AskerId, Askers, Question};
use super::lookups::TableGroup;
use super::reads;

/// One thing a step reads of the package manifests or the compiler options. The first name
/// of a question about a file is the directory of the file, since every file there gets the
/// same answer.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub(in crate::static_resolution) enum PackageQuestion {
    /// The module format the nearest manifest states.
    Format(Box<str>),
    /// How TypeScript loads the modules a file names, statically and by an import call.
    Loaders(Box<str>),
    /// What the manifest in a directory names for the directory itself.
    Folder(Box<str>),
    /// The entry of a workspace package the nearest manifest depends on.
    WorkspaceEntry(Box<str>, Box<str>),
    /// The file a specifier selects in the root `imports`.
    ImportAlias {
        directory: Box<str>,
        specifier: Box<str>,
        typescript: bool,
        require: bool,
    },
    /// Whether the root `imports` spell a specifier in full.
    ExactImport(Box<str>),
    /// Whether the root `imports` spell a specifier in full and a nested package holds the
    /// directory.
    NestedImport(Box<str>, Box<str>),
    /// The registry package a dependency name selects.
    Dependency(Box<str>, Box<str>),
    /// The language of the entry of an installed package.
    EntryLanguage(Box<str>, Box<str>),
}

impl PackageQuestion {
    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Format(name)
            | Self::Loaders(name)
            | Self::Folder(name)
            | Self::ExactImport(name) => name.len(),
            Self::WorkspaceEntry(directory, name)
            | Self::NestedImport(directory, name)
            | Self::Dependency(directory, name)
            | Self::EntryLanguage(directory, name)
            | Self::ImportAlias {
                directory,
                specifier: name,
                ..
            } => directory.len().saturating_add(name.len()),
        }
    }
}

/// Records what the running step reads of the manifests, whatever the answer is.
pub(in crate::static_resolution) fn record_package(question: impl FnOnce() -> PackageQuestion) {
    reads(|reads| reads.asking.package(question()));
}

/// Everything the ECMAScript passes read beside the files and the graph.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct JavaScriptContext {
    pub(super) modules: Arc<ModuleContext>,
    pub(super) packages: Arc<NpmPackages>,
}

impl JavaScriptContext {
    /// The steps of `askers`, the index of the publication `self` belongs to, that `now`
    /// answers differently. `None` when the files have another owner, which every pass reads
    /// without a record.
    ///
    /// A step that keeps no list of its questions counts as differing.
    #[rift_tracing::timed("analysis.static_package_check", component = "analysis")]
    pub(super) fn differing(&self, now: &Self, askers: &Askers) -> Option<BTreeSet<AskerId>> {
        if self == now {
            return Some(BTreeSet::new());
        }
        if !self.modules.has_owner_of(&now.modules) {
            return None;
        }
        let parts = askers.asked().parts();
        let compare = |at: usize| {
            let differing = |question: &Question| match question {
                Question::Package(question) => !self.answers_alike(now, question),
                _ => false,
            };
            parts[at]
                .iter()
                .filter(|(_, question, _)| differing(question))
                .flat_map(|(_, _, numbers)| numbers.as_slice())
                .copied()
                .collect::<Vec<_>>()
        };
        let unlisted = askers.of(&Question::Unlisted(TableGroup::EcmaScript));
        Some(
            each_part(parts.len(), compare)
                .into_iter()
                .flatten()
                .chain(unlisted.iter().copied())
                .collect(),
        )
    }

    fn answers_alike(&self, now: &Self, question: &PackageQuestion) -> bool {
        // The comparison is not part of the work of a pass.
        let work = &mut Work::new();
        let (modules, packages) = (&self.modules, &self.packages);
        match question {
            PackageQuestion::Format(directory) => {
                modules.format(directory, work) == now.modules.format(directory, work)
            }
            PackageQuestion::Loaders(directory) => {
                modules.loaders(directory) == now.modules.loaders(directory)
            }
            PackageQuestion::Folder(directory) => {
                modules.folder(directory) == now.modules.folder(directory)
            }
            PackageQuestion::WorkspaceEntry(directory, package) => {
                modules.workspace_entry(directory, package, work)
                    == now.modules.workspace_entry(directory, package, work)
            }
            PackageQuestion::ImportAlias {
                directory,
                specifier,
                typescript,
                require,
            } => {
                let consumer = (*typescript, *require);
                modules.import_alias(directory, specifier, consumer, work)
                    == now
                        .modules
                        .import_alias(directory, specifier, consumer, work)
            }
            PackageQuestion::ExactImport(specifier) => {
                modules.exact_import(specifier) == now.modules.exact_import(specifier)
            }
            PackageQuestion::NestedImport(directory, specifier) => {
                modules.exact_nested_import(directory, specifier, work)
                    == now.modules.exact_nested_import(directory, specifier, work)
            }
            PackageQuestion::Dependency(directory, name) => {
                packages.dependency(directory, name) == now.packages.dependency(directory, name)
            }
            PackageQuestion::EntryLanguage(directory, name) => {
                packages.entry_language(directory, name)
                    == now.packages.entry_language(directory, name)
            }
        }
    }
}
