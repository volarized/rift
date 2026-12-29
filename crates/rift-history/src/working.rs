//! Git file conversions using built-in filters alone.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gix::worktree::stack::state::attributes::Source;
use gix::{bstr::ByteSlice as _, filter::plumbing::pipeline::convert::ToGitOutcome};
use rift_error::{RiftError, errors};

use crate::GitIndexSnapshot;
use crate::repository::{Repository, TreeFile};

const ATTRIBUTES_FILE: &str = ".gitattributes";
const FILTER_ATTRIBUTE: &str = "filter";
const WORKING_TREE_ENCODING_ATTRIBUTE: &str = "working-tree-encoding";
const UTF16_ENCODING_PREFIX: &str = "UTF-16";

/// File bytes after built-in Git conversion, or an attribute refusing conversion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkingForm {
    /// File bytes after the built-in conversions alone: `eol`,
    /// `ident`, and `working-tree-encoding`.
    Converted(Vec<u8>),
    /// The path's attributes name a `filter` driver, whose external command a
    /// read never runs.
    Filtered {
        /// The driver the `filter` attribute names.
        driver: String,
    },
    /// The path's `working-tree-encoding` names UTF-16, which the built-in
    /// conversion does not write back.
    Encoded {
        /// The encoding the attribute names.
        encoding: String,
    },
}

impl Repository {
    /// The converter that reads committed files in the working form, with the
    /// pipeline's external drivers cleared.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for an unreadable index or attribute file.
    pub fn working_forms(&self) -> Result<WorkingForms<'_>, RiftError> {
        let repository = self.driver_free()?;
        let (pipeline, index) = repository
            .filter_pipeline(None)
            .map_err(|error| unbuilt_pipeline(&error))?;
        let parts = pipeline.into_parts();
        Ok(WorkingForms::new(
            self,
            repository,
            parts,
            FormsIndex::Loaded(Box::new(index)),
        ))
    }

    /// As [`Self::working_forms`], with the entries `snapshot` holds, whatever Git wrote into
    /// its index since.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for an unreadable attribute file.
    pub fn working_forms_at(
        &self,
        snapshot: &GitIndexSnapshot,
    ) -> Result<WorkingForms<'_>, RiftError> {
        let repository = self.driver_free()?;
        let attributes = repository
            .attributes_only(&snapshot.index, Source::WorktreeThenIdMapping)
            .map_err(|error| unbuilt_pipeline(&error))?
            .detach();
        let parts = gix::filter::Pipeline::new(&repository, attributes)
            .map_err(|error| unbuilt_pipeline(&error))?
            .into_parts();
        let index = FormsIndex::Captured(Arc::clone(&snapshot.index));
        Ok(WorkingForms::new(self, repository, parts, index))
    }

    /// The attribute files Git reads for the workspace files at `paths`, whether or not a file is
    /// there: those of the folders above them, up to the top of the working tree, the one of the
    /// repository, and those of the system and the user.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for a configured location that names no path.
    pub fn attribute_files<'path>(
        &self,
        paths: impl Iterator<Item = &'path str>,
    ) -> Result<BTreeSet<PathBuf>, RiftError> {
        let outside = self.inner.attribute_global_paths().map_err(|error| {
            errors::history::storage()
                .operation("locate attribute files")
                .detail(&error)
                .error()
        })?;
        let mut files = outside.into_iter().collect::<BTreeSet<_>>();
        files.insert(self.common_directory.join("info/attributes"));
        for path in paths {
            let path = repository_path(&self.prefix, path);
            for folder in Path::new(&path).ancestors().skip(1) {
                // The folders above one seen before were seen with it.
                if !files.insert(self.worktree_root().join(folder).join(ATTRIBUTES_FILE)) {
                    break;
                }
            }
        }
        Ok(files)
    }

    /// A copy of this repository whose configuration holds no `filter`
    /// section, so no pipeline built from it knows an external driver.
    pub(crate) fn driver_free(&self) -> Result<gix::Repository, RiftError> {
        let mut repository = self.inner.clone();
        let mut snapshot = repository.config_snapshot_mut();
        let names: Vec<Option<gix::bstr::BString>> = snapshot
            .sections_by_name(FILTER_ATTRIBUTE)
            .map(|sections| {
                sections
                    .map(|section| section.header().subsection_name().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        for name in &names {
            while snapshot
                .remove_section(FILTER_ATTRIBUTE, name.as_ref().map(|name| name.as_bstr()))
                .is_some()
            {}
        }
        snapshot.commit().map_err(|error| {
            errors::history::storage()
                .operation("drop filter configuration")
                .detail(&error)
                .error()
        })?;
        Ok(repository)
    }
}

fn unbuilt_pipeline(error: &gix::Error) -> RiftError {
    errors::history::storage()
        .operation("build filter pipeline")
        .detail(error)
        .error()
}

/// The Git index whose entries a conversion looks up.
enum FormsIndex {
    /// The one that was read for the conversions.
    Loaded(Box<gix::worktree::IndexPersistedOrInMemory>),
    /// The one the caller took its other answers from.
    Captured(Arc<gix::index::File>),
}

impl FormsIndex {
    /// The blob that is stored for the file at `path`.
    fn blob(&self, path: &str) -> Option<gix::ObjectId> {
        let entry = match self {
            Self::Loaded(index) => index.entry_by_path(path.into()),
            Self::Captured(index) => index.entry_by_path(path.into()),
        };
        entry.map(|entry| entry.id)
    }
}

/// File conversions sharing one attribute cache and built-in Git pipeline.
pub struct WorkingForms<'source> {
    source: &'source Repository,
    repository: gix::Repository,
    pipeline: gix::filter::plumbing::Pipeline,
    attributes: gix::worktree::Stack,
    selected: gix::attrs::search::Outcome,
    index: FormsIndex,
    has_read_index: bool,
}

impl std::fmt::Debug for WorkingForms<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkingForms")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

impl<'source> WorkingForms<'source> {
    fn new(
        source: &'source Repository,
        repository: gix::Repository,
        (mut pipeline, attributes): (gix::filter::plumbing::Pipeline, gix::worktree::Stack),
        index: FormsIndex,
    ) -> Self {
        pipeline.options_mut().drivers.clear();
        let selected = attributes
            .selected_attribute_matches([FILTER_ATTRIBUTE, WORKING_TREE_ENCODING_ATTRIBUTE]);
        Self {
            source,
            repository,
            pipeline,
            attributes,
            selected,
            index,
            has_read_index: false,
        }
    }

    /// Whether the last conversion to the repository form depended on what Git's index stores
    /// for its file, as one of CRLF text under `core.autocrlf` does.
    #[must_use]
    pub const fn has_read_index(&self) -> bool {
        self.has_read_index
    }

    /// `file` at its revision in the working form. A path whose attributes
    /// name a `filter` driver or a UTF-16 `working-tree-encoding` answers
    /// that attribute without reading the blob.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for a blob past `bytes_max`, an unreadable
    /// object store or attribute file, or a conversion that fails.
    pub fn form(&mut self, file: &TreeFile, bytes_max: usize) -> Result<WorkingForm, RiftError> {
        self.convert(file.stored_path(), Conversion::ToWorktree(file, bytes_max))
    }

    /// Converts captured worktree bytes to repository form using Git's index and attributes.
    ///
    /// # Errors
    /// Returns [`RiftError`] for unreadable attributes, index objects or failed conversions.
    pub fn repository_form(&mut self, path: &str, bytes: &[u8]) -> Result<WorkingForm, RiftError> {
        self.has_read_index = false;
        self.convert(path, Conversion::ToRepository(bytes))
    }

    fn convert(&mut self, path: &str, direction: Conversion<'_>) -> Result<WorkingForm, RiftError> {
        let repository_path = repository_path(&self.source.prefix, path);
        let platform = self
            .attributes
            .at_entry(repository_path.as_str(), None, &self.repository.objects)
            .map_err(|error| {
                errors::history::storage()
                    .operation("read attributes")
                    .detail(&error)
                    .error()
            })?;
        self.selected.reset();
        platform.matching_attributes(&mut self.selected);
        if let Some(driver) = attribute_value(&self.selected, FILTER_ATTRIBUTE) {
            return Ok(WorkingForm::Filtered { driver });
        }
        if let Some(encoding) = attribute_value(&self.selected, WORKING_TREE_ENCODING_ATTRIBUTE)
            .filter(|encoding| {
                encoding
                    .to_ascii_uppercase()
                    .starts_with(UTF16_ENCODING_PREFIX)
            })
        {
            return Ok(WorkingForm::Encoded { encoding });
        }
        let bytes = match direction {
            Conversion::ToWorktree(file, bytes_max) => {
                std::borrow::Cow::Owned(self.source.blob_bytes(file, bytes_max)?)
            }
            Conversion::ToRepository(bytes) => std::borrow::Cow::Borrowed(bytes),
        };
        let bytes = bytes.as_ref();
        if matches!(direction, Conversion::ToRepository(_)) {
            return convert_repository_bytes(
                &mut self.pipeline,
                &self.repository,
                (&self.index, &mut self.has_read_index),
                &platform,
                &repository_path,
                bytes,
            );
        }
        let converted = self
            .pipeline
            .convert_to_worktree(
                bytes,
                repository_path.as_str().into(),
                &mut |_, outcome| {
                    platform.matching_attributes(outcome);
                },
                gix::filter::plumbing::pipeline::convert::to_worktree::Options::default(),
            )
            .map_err(|error| {
                errors::history::storage()
                    .operation("convert to working form")
                    .detail(error)
                    .error()
            })?;
        let converted = converted.as_bytes().ok_or_else(|| {
            errors::history::storage()
                .operation("convert to working form")
                .detail("a driver answered")
                .error()
        })?;
        Ok(WorkingForm::Converted(converted.to_vec()))
    }
}

fn convert_repository_bytes(
    pipeline: &mut gix::filter::plumbing::Pipeline,
    repository: &gix::Repository,
    (index, has_read_index): (&FormsIndex, &mut bool),
    platform: &gix::worktree::stack::Platform<'_>,
    repository_path: &str,
    bytes: &[u8],
) -> Result<WorkingForm, RiftError> {
    let converted = pipeline
        .convert_to_git(
            bytes,
            std::path::Path::new(repository_path),
            &mut |_, outcome| {
                platform.matching_attributes(outcome);
            },
            &mut |buffer| {
                *has_read_index = true;
                let Some(id) = index.blob(repository_path) else {
                    return Ok(None);
                };
                let blob = repository.find_blob(id)?;
                buffer.clear();
                buffer.extend_from_slice(&blob.data);
                Ok(Some(()))
            },
        )
        .map_err(|error| {
            errors::history::storage()
                .operation("convert to repository form")
                .detail(error)
                .error()
        })?;
    match converted {
        ToGitOutcome::Unchanged(bytes) | ToGitOutcome::Buffer(bytes) => {
            Ok(WorkingForm::Converted(bytes.to_vec()))
        }
        ToGitOutcome::Process(_) => Err(errors::history::storage()
            .operation("convert to repository form")
            .detail("a driver answered")
            .error()),
    }
}

#[derive(Clone, Copy)]
enum Conversion<'a> {
    ToRepository(&'a [u8]),
    ToWorktree(&'a TreeFile, usize),
}

/// The value the selected attribute `name` is set to, if it is set to one.
fn attribute_value(selected: &gix::attrs::search::Outcome, name: &str) -> Option<String> {
    selected
        .iter_selected()
        .filter(|matched| matched.assignment.name.as_str() == name)
        .find_map(|matched| match matched.assignment.state {
            gix::attrs::StateRef::Value(value) => Some(value.as_bstr().to_str_lossy().into_owned()),
            _ => None,
        })
}

/// The repository-relative spelling of a workspace-relative `path`.
pub(crate) fn repository_path(prefix: &str, path: &str) -> String {
    if prefix.is_empty() {
        path.to_owned()
    } else {
        format!("{prefix}/{path}")
    }
}

#[cfg(test)]
mod tests;
