//! Committed files in their working form, using built-in Git conversions alone.

use gix::bstr::ByteSlice as _;
use rift_error::{RiftError, errors};

use crate::repository::{Repository, TreeFile};

const FILTER_ATTRIBUTE: &str = "filter";
const WORKING_TREE_ENCODING_ATTRIBUTE: &str = "working-tree-encoding";
const UTF16_ENCODING_PREFIX: &str = "UTF-16";

/// One committed file in the form the working tree holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkingForm {
    /// The committed bytes after the built-in conversions alone: `eol`,
    /// `ident`, and `working-tree-encoding`.
    Converted(Vec<u8>),
    /// The path's attributes name a `filter` driver, whose smudge command a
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
        let (pipeline, _index) = repository.filter_pipeline(None).map_err(|error| {
            errors::history::storage()
                .operation("build filter pipeline")
                .detail(&error)
                .error()
        })?;
        let (mut pipeline, attributes) = pipeline.into_parts();
        pipeline.options_mut().drivers.clear();
        let selected = attributes
            .selected_attribute_matches([FILTER_ATTRIBUTE, WORKING_TREE_ENCODING_ATTRIBUTE]);
        Ok(WorkingForms {
            source: self,
            repository,
            pipeline,
            attributes,
            selected,
        })
    }

    /// A copy of this repository whose configuration holds no `filter`
    /// section, so no pipeline built from it knows an external driver.
    fn driver_free(&self) -> Result<gix::Repository, RiftError> {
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

/// Committed files read in the working form: one attribute lookup and one
/// built-in conversion pipeline, reused across the paths one comparison reads.
pub struct WorkingForms<'source> {
    source: &'source Repository,
    repository: gix::Repository,
    pipeline: gix::filter::plumbing::Pipeline,
    attributes: gix::worktree::Stack,
    selected: gix::attrs::search::Outcome,
}

impl std::fmt::Debug for WorkingForms<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkingForms")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

impl WorkingForms<'_> {
    /// `file` at its revision in the working form. A path whose attributes
    /// name a `filter` driver or a UTF-16 `working-tree-encoding` answers
    /// that attribute without reading the blob.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for a blob past `bytes_max`, an unreadable
    /// object store or attribute file, or a conversion that fails.
    pub fn form(&mut self, file: &TreeFile, bytes_max: usize) -> Result<WorkingForm, RiftError> {
        let repository_path = repository_path(&self.source.prefix, &file.path);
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
        let bytes = self.source.blob_bytes(file, bytes_max)?;
        let converted = self
            .pipeline
            .convert_to_worktree(
                &bytes,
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
fn repository_path(prefix: &str, path: &str) -> String {
    if prefix.is_empty() {
        path.to_owned()
    } else {
        format!("{prefix}/{path}")
    }
}

#[cfg(test)]
mod tests;
