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
use crate::analyzer::module::typescript::ModuleReader;

/// One thing a step reads of manifests or compiler options. Compiler questions name the
/// importing file; manifest scope questions name its directory.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub(in crate::static_resolution) enum PackageQuestion {
    /// The importing file's program dependency and loader answer.
    Configuration(Box<str>),
    /// The module format the nearest manifest states.
    Format(Box<str>),
    /// What the manifest in a directory names for the directory itself.
    Folder(Box<str>),
    /// Where a specifier leads that names the package itself or a workspace package.
    PackagePlace {
        directory: Box<str>,
        specifier: Box<str>,
        reader: ModuleReader,
    },
    /// The file a specifier selects in the `imports` of the nearest manifest.
    ImportAlias {
        directory: Box<str>,
        specifier: Box<str>,
        reader: ModuleReader,
    },
    /// The paths the compiler options have for a specifier before any package.
    Mapped(Box<str>, Box<str>),
    /// Whether the `imports` of the nearest manifest spell a specifier in full.
    ExactImport(Box<str>, Box<str>),
    /// Whether the root `imports` spell a specifier in full and a nested package holds the
    /// directory.
    NestedImport(Box<str>, Box<str>),
    /// The registry package a dependency name selects.
    Dependency(Box<str>, Box<str>),
    /// The runtime route selected at this import site.
    Installed {
        directory: Box<str>,
        specifier: Box<str>,
        reader: ModuleReader,
    },
}

impl PackageQuestion {
    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Configuration(name) | Self::Format(name) | Self::Folder(name) => name.len(),
            Self::Mapped(directory, name)
            | Self::ExactImport(directory, name)
            | Self::NestedImport(directory, name)
            | Self::Dependency(directory, name)
            | Self::Installed {
                directory,
                specifier: name,
                ..
            }
            | Self::PackagePlace {
                directory,
                specifier: name,
                ..
            }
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
        if Arc::ptr_eq(&self.modules, &now.modules) && Arc::ptr_eq(&self.packages, &now.packages) {
            return Some(BTreeSet::new());
        }
        if !self.modules.has_owner_of(&now.modules) {
            return None;
        }
        if Arc::ptr_eq(&self.packages, &now.packages)
            && let Some(changed) = self.modules.changed_configurations(&now.modules)
        {
            if changed.is_empty() {
                return Some(BTreeSet::new());
            }
            let candidates = changed
                .iter()
                .flat_map(|path| {
                    askers.of(&Question::Package(PackageQuestion::Configuration(
                        path.as_str().into(),
                    )))
                })
                .copied()
                .collect::<BTreeSet<_>>();
            let mut differing = candidates
                .into_iter()
                .filter(|number| {
                    let Some(asker) = askers.name(*number) else {
                        return false;
                    };
                    askers
                        .questions(asker)
                        .iter()
                        .any(|question| match question.as_ref() {
                            Question::Package(question) => !self.answers_alike(now, question),
                            _ => false,
                        })
                })
                .collect::<BTreeSet<_>>();
            differing.extend(askers.of(&Question::Unlisted(TableGroup::EcmaScript)));
            return Some(differing);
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
            PackageQuestion::Configuration(from) => {
                modules.loaders(from) == now.modules.loaders(from)
            }
            PackageQuestion::Format(directory) => {
                modules.format(directory, work) == now.modules.format(directory, work)
            }
            PackageQuestion::Folder(directory) => {
                modules.folder(directory) == now.modules.folder(directory)
            }
            PackageQuestion::PackagePlace {
                directory,
                specifier,
                reader,
            } => {
                modules.package_place(directory, specifier, *reader, work)
                    == now
                        .modules
                        .package_place(directory, specifier, *reader, work)
            }
            PackageQuestion::ImportAlias {
                directory,
                specifier,
                reader,
            } => {
                modules.import_alias(directory, specifier, *reader, work)
                    == now
                        .modules
                        .import_alias(directory, specifier, *reader, work)
            }
            PackageQuestion::Mapped(directory, specifier) => {
                modules.mappings_alike(&now.modules, directory, specifier)
            }
            PackageQuestion::ExactImport(directory, specifier) => {
                modules.exact_import(directory, specifier, work)
                    == now.modules.exact_import(directory, specifier, work)
            }
            PackageQuestion::NestedImport(directory, specifier) => {
                modules.exact_nested_import(directory, specifier, work)
                    == now.modules.exact_nested_import(directory, specifier, work)
            }
            PackageQuestion::Dependency(directory, name) => {
                packages.dependency(directory, name) == now.packages.dependency(directory, name)
            }
            PackageQuestion::Installed {
                directory,
                specifier,
                reader,
            } => {
                packages.answer(modules, directory, specifier, *reader, work, None)
                    == now
                        .packages
                        .answer(&now.modules, directory, specifier, *reader, work, None)
            }
        }
    }
}
