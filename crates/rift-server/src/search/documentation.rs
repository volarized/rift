//! Documentation projection over the request's captured project sources.

use rift_error::RiftError;
use rift_index::{DocumentationLayer, DocumentationProjection, DocumentationProjectionTarget};
use rift_protocol::documentation::{
    DocumentationContentIdentity, DocumentationSourceIdentity, DocumentationStage,
    DocumentationWarning, DocumentationWarningKind,
};
use rift_protocol::read::TextRange;

use super::{
    DocumentIdentity, FusedCandidate, ParsedQuery, Path, PathMatcher, ProjectPath, RankingInput,
    ReadWarning, Resolution, ResolvedCandidate, SearchHit, SearchHitTarget, SearchParamsTarget,
    SearchScope, WorkspaceIndex, includes, matched_fields, query_line, resolve_candidate,
    text_range,
};

/// Metadata held for one search, without another copy of source content.
pub(super) struct SearchDocumentation<'a> {
    projection: DocumentationProjection<'a>,
    index: &'a WorkspaceIndex,
    resolution: Resolution<'a>,
    warnings: Vec<ReadWarning>,
}

impl<'a> SearchDocumentation<'a> {
    /// Joins the documentation layers one search projects onto: the project's, then the
    /// `force_include` files'.
    ///
    /// Each layer was built once by the index that owns it, so joining one costs a
    /// reference. A layer whose build fails is left out and the answer warns
    /// `documentation_unavailable` naming it; the search itself is answered.
    pub(super) fn new(
        index: &'a WorkspaceIndex,
        scope: &SearchScope,
        resolution: Resolution<'a>,
    ) -> Self {
        let mut joined = JoinedLayers::default();
        if scope != &SearchScope::Global {
            joined.join("project", index.documentation_layer());
        }
        if let Some(extra) = resolution.force_include {
            joined.join("force_include", extra.documentation_layer());
        }
        Self {
            projection: joined.projection,
            index,
            resolution,
            warnings: joined.warnings,
        }
    }

    /// The `documentation_unavailable` warnings for the layers this search left out.
    pub(super) fn warnings(&self) -> &[ReadWarning] {
        &self.warnings
    }

    pub(super) fn admits(
        &self,
        identity: &DocumentIdentity,
        matcher: Option<&PathMatcher>,
        root: &Path,
    ) -> Option<bool> {
        let source = self.projection.document_source(identity)?;
        Some(match &source.source {
            DocumentationSourceIdentity::Package { .. } => false,
            DocumentationSourceIdentity::Project { path } => {
                let Ok(path) = ProjectPath::new(path.0.as_str()) else {
                    return Some(false);
                };
                includes(matcher, root, &path)
                    || self
                        .resolution
                        .force_include
                        .is_some_and(|extra| extra.documentation().source(source).is_some())
            }
        })
    }

    pub(super) fn project(
        &self,
        inputs: &[RankingInput],
        target: SearchParamsTarget,
        query: &ParsedQuery,
    ) -> Result<Vec<RankingInput>, RiftError> {
        let target = match target {
            SearchParamsTarget::Documentation => DocumentationProjectionTarget::Documentation,
            SearchParamsTarget::All => DocumentationProjectionTarget::All,
            _ => return Ok(inputs.to_vec()),
        };
        let mut failure = None;
        let projected = self.projection.project(inputs, target, |identity, source| {
            let range = match self.document_range(identity) {
                Ok(range) => range?,
                Err(error) => {
                    failure.get_or_insert(error);
                    return None;
                }
            };
            let content = captured_content(self.index, self.resolution, source)?;
            let start = usize::try_from(range.start).ok()?;
            let end = usize::try_from(range.end).ok()?;
            let (_, found, _) = query_line(content.get(start..end)?, query)?;
            Some(TextRange {
                start: range.start.checked_add(found.start)?,
                end: range.start.checked_add(found.end)?,
            })
        });
        if let Some(error) = failure {
            return error.fail();
        }
        projected
    }

    fn document_range(&self, identity: &DocumentIdentity) -> Result<Option<TextRange>, RiftError> {
        if let Some(range) = self.projection.document_range(identity) {
            return Ok(Some(range.clone()));
        }
        let Some(resolved) = resolve_candidate(self.index, self.resolution, identity)? else {
            return Ok(None);
        };
        let range = match resolved {
            ResolvedCandidate::Declaration(_, found) => found.symbol.range,
            ResolvedCandidate::SourceFile(_) | ResolvedCandidate::TextFile(_) => return Ok(None),
        };
        Ok(Some(text_range(range)))
    }

    pub(super) fn hit(&self, candidate: &FusedCandidate) -> Option<SearchHit> {
        let mut documentation = self.projection.hit(candidate.identity())?;
        let (path, unit) = match &documentation.block.source.source {
            DocumentationSourceIdentity::Project { path } => (Some(path.clone()), None),
            DocumentationSourceIdentity::Package { unit } => (None, Some(unit.clone())),
        };
        if let Some(path) = &path
            && let Ok(path) = ProjectPath::new(path.0.clone())
            && let Some(file) = self
                .index
                .file(&path)
                .or_else(|| self.resolution.force_include?.file(&path))
        {
            documentation.block.range = file.original_range(documentation.block.range);
            for chunk in &mut documentation.block.chunks {
                chunk.range = file.original_range(chunk.range.clone());
            }
            documentation.source.byte_length = file.original_len();
        }
        Some(SearchHit {
            range: Some(documentation.block.range.clone()),
            line: Some(documentation.block.line),
            hit: SearchHitTarget::Documentation {
                documentation: Box::new(documentation),
            },
            score: Some(candidate.score()),
            matched_by: matched_fields(candidate),
            source: None,
            path,
            unit,
            traversal_path: None,
            distance: None,
            change: None,
            last_revision: None,
        })
    }
}

/// The layers one search joined so far, and a warning for each one it left out.
#[derive(Default)]
struct JoinedLayers<'a> {
    projection: DocumentationProjection<'a>,
    warnings: Vec<ReadWarning>,
}

impl<'a> JoinedLayers<'a> {
    fn join(
        &mut self,
        documentation: &str,
        layer: Result<&'a DocumentationLayer<'static>, &RiftError>,
    ) {
        match layer {
            Ok(layer) => {
                let projection = std::mem::take(&mut self.projection);
                self.projection = projection.with_layer(layer);
            }
            Err(error) => {
                rift_tracing::warn!(
                    component = "search",
                    operation = "search.documentation",
                    documentation,
                    %error,
                    "a documentation layer was left out of the search"
                );
                self.warnings.push(ReadWarning::DocumentationUnavailable {
                    detail: format!(
                        "the {documentation} documentation was left out of this answer: {error}"
                    ),
                });
            }
        }
    }
}

/// The captured bytes one documentation source names, from the project or the
/// `force_include` files; the lookup never reads a file. A package source is held by the
/// global index, so no local content answers it.
fn captured_content<'a>(
    index: &'a WorkspaceIndex,
    resolution: Resolution<'a>,
    identity: &DocumentationContentIdentity,
) -> Option<&'a str> {
    match &identity.source {
        DocumentationSourceIdentity::Project { .. } => index
            .documentation_content(identity)
            .or_else(|| resolution.force_include?.documentation_content(identity)),
        DocumentationSourceIdentity::Package { .. } => None,
    }
}

/// Copies each complete excerpt for the returned page.
pub(super) fn populate_sources(
    results: &mut [SearchHit],
    index: &WorkspaceIndex,
    resolution: Resolution<'_>,
) -> Vec<ReadWarning> {
    populate_sources_from(results, |identity| {
        captured_content(index, resolution, identity)
    })
}

fn populate_sources_from<'a>(
    results: &mut [SearchHit],
    mut content: impl FnMut(&DocumentationContentIdentity) -> Option<&'a str>,
) -> Vec<ReadWarning> {
    rift_tracing::traced!(component = "search", operation = "search.sources", {
        let mut warnings = Vec::new();
        for hit in results {
            let SearchHitTarget::Documentation { documentation } = &hit.hit else {
                continue;
            };
            let Some(content) = content(&documentation.block.source) else {
                warn(
                    &mut warnings,
                    &documentation.block.source,
                    DocumentationWarningKind::SourceUnavailable,
                );
                continue;
            };
            let range = &documentation.block.range;
            let decoded = hit
                .path
                .as_ref()
                .and_then(|path| {
                    rift_core::source_text::byte_map(Path::new(&path.0), content)
                        .ok()
                        .flatten()
                })
                .and_then(|map| map.decoded_range(range));
            let range = decoded.as_ref().unwrap_or(range);
            let (Ok(start), Ok(end)) = (usize::try_from(range.start), usize::try_from(range.end))
            else {
                continue;
            };
            let Some(exact) = content.get(start..end) else {
                warn(
                    &mut warnings,
                    &documentation.block.source,
                    DocumentationWarningKind::SourceUnavailable,
                );
                continue;
            };
            hit.source = Some(exact.to_owned());
        }
        warnings
    })
}

fn warn(
    warnings: &mut Vec<ReadWarning>,
    source: &DocumentationContentIdentity,
    kind: DocumentationWarningKind,
) {
    if let Some(warning) = warnings.iter_mut().find_map(|warning| match warning {
        ReadWarning::Documentation { warning }
            if warning.source == *source && warning.kind == kind =>
        {
            Some(warning)
        }
        _ => None,
    }) {
        warning.count += 1;
    } else {
        warnings.push(ReadWarning::Documentation {
            warning: DocumentationWarning {
                source: source.clone(),
                stage: DocumentationStage::Index,
                kind,
                count: 1,
            },
        });
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use rift_core::{SourceVisibility, TextFileInclusion};
    use rift_index::{DocumentationLayer, WorkspaceIndexLimits};

    use super::{JoinedLayers, ReadWarning, WorkspaceIndex};

    /// A layer that refuses leaves its documentation out of the answer and says so once,
    /// instead of failing the search that reached for it.
    #[test]
    fn a_refused_layer_is_left_out_with_one_warning_naming_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("README.md"),
            "# Beacon\n\nBeacon docs\n",
        )?;
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )?;
        let collection = index.documentation();
        let refused = DocumentationLayer::borrowed(&[collection, collection])
            .expect_err("one source held by two collections refuses the layer");
        assert_eq!(
            refused.slug(),
            rift_error::errors::analysis::documentation_duplicate_source::SLUG
        );

        let mut joined = JoinedLayers::default();
        joined.join("project", Err(&refused));
        let [ReadWarning::DocumentationUnavailable { detail }] = joined.warnings.as_slice() else {
            return Err(format!(
                "one warning names the left-out layer: {:?}",
                joined.warnings
            )
            .into());
        };
        assert!(
            detail.starts_with("the project documentation was left out of this answer: "),
            "the warning names the layer and carries the refusal: {detail}"
        );
        assert!(detail.ends_with(&refused.to_string()));
        Ok(())
    }
}
