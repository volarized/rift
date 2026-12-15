//! Package and component context for source-bound framework syntax.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rift_core::ProjectPath;
use rift_error::{RiftError, errors};
use rift_protocol::configuration::SyntaxFrameworkConfiguration;
use rift_protocol::read::{ReadWarning, SourceAddress, SyntaxFramework};
use rift_syntax::{AngularTemplate, ByteRange, SyntaxDocument, SyntaxLimits, SyntaxSource};

use crate::analyzer::module::typescript::PACKAGE_MANIFEST;
use crate::{PackageSource, PathMatcher};

#[cfg(test)]
#[path = "framework_tests.rs"]
mod tests;

/// Framework interpretation for one source under its own package or component.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedFramework {
    /// Whether this source is an Angular external template.
    pub angular: bool,
    /// Original ranges of Angular templates owned by TypeScript components.
    pub templates: Vec<ByteRange>,
}

/// Framework context resolved from bounded captured sources and explicit selections.
/// Raw syntax facts remain independent of this value.
#[derive(Debug, Default)]
pub struct FrameworkContext {
    files: BTreeMap<ProjectPath, ResolvedFramework>,
    identities: BTreeMap<ProjectPath, Option<rift_core::FileIdentity>>,
    warnings: Vec<ReadWarning>,
    provider_calls: u64,
}

impl ResolvedFramework {
    /// Applies the retained interpretation to a captured source under its syntax bounds.
    ///
    /// The caller retains the source whose file identity admitted this context. Ordinary syntax
    /// and every original range remain unchanged when interpretation is unavailable. An
    /// interpretation whose syntax facts fail their checks returns the ordinary syntax
    /// with one warning. [`FrameworkContext::apply_for_publication`] records the refusal.
    ///
    /// # Errors
    /// Returns source witness, range, parser, or aggregate syntax-bound failures.
    pub fn apply(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
        document: SyntaxDocument,
    ) -> Result<(SyntaxDocument, Vec<ReadWarning>, u64), RiftError> {
        self.apply_with_refusal(source, limits, document, |_| {})
    }

    fn apply_with_refusal(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
        document: SyntaxDocument,
        report: impl FnOnce(&RiftError),
    ) -> Result<(SyntaxDocument, Vec<ReadWarning>, u64), RiftError> {
        let mut calls = 0;
        match self.interpret(source, limits, &document, &mut calls) {
            Ok(Some(interpreted)) => Ok((interpreted, Vec::new(), calls)),
            Ok(None) => Ok((document, Vec::new(), calls)),
            Err(error) if facts_refused(&error) => {
                report(&error);
                Ok((
                    document,
                    vec![warning(
                        source.path,
                        SyntaxFramework::Angular,
                        "Framework interpretation failed validation; original source is retained.",
                    )],
                    calls,
                ))
            }
            Err(error) => Err(error),
        }
    }

    /// The interpreted document, or `None` when no interpretation applies to `original`.
    fn interpret(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
        original: &SyntaxDocument,
        calls: &mut u64,
    ) -> Result<Option<SyntaxDocument>, RiftError> {
        let mut interpreted: Option<SyntaxDocument> = None;
        if self.angular
            && original.language() != &rift_syntax::ShippedLanguage::HtmlAngular.language()
        {
            interpreted = Some(
                rift_syntax::language::definition(rift_syntax::ShippedLanguage::HtmlAngular)
                    .syntax_provider()
                    .analyze(source, limits)?,
            );
            *calls += 1;
        }
        if !self.templates.is_empty() {
            let current = interpreted.as_ref().unwrap_or(original);
            let appended =
                rift_syntax::append_angular_templates(source, limits, current, &self.templates)?;
            interpreted = Some(appended);
            *calls += u64::try_from(
                self.templates
                    .iter()
                    .filter(|range| range.start < range.end)
                    .count(),
            )
            .unwrap_or(u64::MAX);
        }
        Ok(interpreted)
    }
}

/// Whether `error` is a check of interpreted syntax facts refusing them, which leaves the
/// ordinary syntax in place, rather than a source, parser, or syntax bound failure.
fn facts_refused(error: &RiftError) -> bool {
    use rift_error::errors::syntax;
    let slug = error.slug();
    [
        syntax::facts_count_exceeded::SLUG,
        syntax::facts_depth_exceeded::SLUG,
        syntax::facts_kind_invalid::SLUG,
        syntax::facts_name_invalid::SLUG,
        syntax::facts_order_invalid::SLUG,
        syntax::facts_range_invalid::SLUG,
        syntax::facts_reference_invalid::SLUG,
        syntax::facts_structure_invalid::SLUG,
        syntax::facts_text_exceeded::SLUG,
    ]
    .contains(&slug)
}

impl get_size2::GetSize for ResolvedFramework {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        (
            self.templates
                .capacity()
                .saturating_mul(std::mem::size_of::<ByteRange>()),
            tracker,
        )
    }
}

impl FrameworkContext {
    /// Resolves Angular component ownership and explicit framework selections.
    ///
    /// # Errors
    ///
    /// Returns invalid path selection, source-bound parser failure, or cancellation.
    pub fn resolve(
        sources: &[PackageSource<'_>],
        explicit: &[SyntaxFrameworkConfiguration],
        limits: SyntaxLimits,
        cancelled: &(dyn Fn() -> bool + Sync),
        identity: &dyn Fn(&ProjectPath) -> Option<rift_core::FileIdentity>,
    ) -> Result<Self, RiftError> {
        let configuration = rift_protocol::configuration::SyntaxConfiguration {
            frameworks: explicit.to_vec(),
            ..rift_protocol::configuration::SyntaxConfiguration::default()
        };
        if let Some(violation) = configuration.violation() {
            return Err(rift_core::configuration_violation_error(&violation));
        }
        let identities = sources
            .iter()
            .filter_map(|source| Some((source.path(), source.identity()?)))
            .collect();
        let sources: BTreeMap<_, _> = sources
            .iter()
            .map(|source| (source.path(), source.text()))
            .collect();
        let inputs = FrameworkInputs {
            identities,
            manifests: sources
                .keys()
                .filter(|path| file_name(path) == PACKAGE_MANIFEST)
                .map(|path| directory(path))
                .collect(),
            sources,
        };
        if cancelled() {
            return errors::index::workspace_cancelled().fail();
        }
        let explicit = explicit
            .iter()
            .map(|selection| {
                let include = selection
                    .include
                    .iter()
                    .map(|pattern| pattern.0.clone())
                    .collect::<Vec<_>>();
                PathMatcher::build(Path::new("."), &include, &[])
                    .map(|matcher| (selection, matcher))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut answer = Self::default();
        let mut blocked = std::collections::BTreeSet::new();
        for (path, text) in &inputs.sources {
            if !framework_source(path) {
                continue;
            }
            if cancelled() {
                return errors::index::workspace_cancelled().fail();
            }
            let selections = explicit
                .iter()
                .filter(|(selection, matcher)| {
                    !selection.include.is_empty() && matcher.includes(Path::new(path.as_str()))
                })
                .collect::<Vec<_>>();
            if selections.len() > 1 {
                blocked.insert((*path).clone());
                answer.warn(
                    path,
                    SyntaxFramework::Angular,
                    "More than one explicit framework context matches this source.",
                );
                continue;
            }
            let selected = selections.first().map(|(selection, _)| *selection);
            let mut context = ResolvedFramework {
                angular: answer
                    .files
                    .get(*path)
                    .is_some_and(|context| context.angular)
                    || selected.is_some_and(|selection| selection.angular)
                        && ["html", "htm"]
                            .iter()
                            .any(|claimed| claimed.eq_ignore_ascii_case(extension(path))),
                ..ResolvedFramework::default()
            };
            answer.resolve_components(path, text, &inputs, limits, &mut context)?;
            if context.angular || !context.templates.is_empty() {
                answer.files.insert((*path).clone(), context);
            }
        }
        answer.files.retain(|path, _| !blocked.contains(path));
        answer.identities = answer
            .files
            .keys()
            .map(|path| (path.clone(), identity(path)))
            .collect();
        Ok(answer)
    }

    fn resolve_components(
        &mut self,
        path: &ProjectPath,
        text: &str,
        inputs: &FrameworkInputs<'_>,
        limits: SyntaxLimits,
        context: &mut ResolvedFramework,
    ) -> Result<(), RiftError> {
        if !component_source(path, text) {
            return Ok(());
        }
        let Some(provider) = rift_syntax::registry::provider_for_extension(extension(path)) else {
            return Ok(());
        };
        let source = SyntaxSource {
            path,
            text,
            identity: inputs.identities.get(path).copied(),
        };
        self.provider_calls += 1;
        let document = match provider.analyze(source, limits) {
            Ok(document) => document,
            Err(error)
                if matches!(
                    error.slug(),
                    errors::syntax::source_too_large::SLUG
                        | errors::syntax::too_many_syntax_elements::SLUG
                        | errors::syntax::too_deep::SLUG
                ) =>
            {
                self.warn(path, SyntaxFramework::Angular, "Angular component syntax exceeded its configured bounds; original source is retained.");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        for component in rift_syntax::angular_components(source, &document) {
            for template in component.templates {
                match template {
                    AngularTemplate::Inline { range } => context.templates.push(range),
                    AngularTemplate::External { path: authored } => {
                        let target = relative_source(path, &authored);
                        match target.as_ref().filter(|target| inputs.sources.contains_key(target)) {
                            Some(target) if ["html", "htm"].iter().any(|claimed| claimed.eq_ignore_ascii_case(extension(target))) && nearest(&inputs.manifests, target) == nearest(&inputs.manifests, path) => {
                                self.files.entry(target.clone()).or_default().angular = true;
                            }
                            _ => self.warn(path, SyntaxFramework::Angular, "Angular template source is missing or outside its component package."),
                        }
                    }
                    AngularTemplate::Unresolved { .. } => self.warn(path, SyntaxFramework::Angular, "Angular template expression is dynamic or escaped; original source is retained."),
                }
            }
        }
        context.templates.sort_by_key(|range| range.start);
        Ok(())
    }

    /// Context for one captured path, absent when ordinary syntax alone applies.
    #[must_use]
    pub fn for_path(&self, path: &ProjectPath) -> Option<&ResolvedFramework> {
        self.files.get(path)
    }

    /// Whether an existing captured input can change bytes while retaining this context.
    /// Both captures must hold the same path. Its membership and package ownership are then
    /// unchanged, and only manifests, components and interpreted source witnesses
    /// may change the result.
    #[must_use]
    pub fn retains_edited_source(&self, path: &ProjectPath, before: &str, after: &str) -> bool {
        self.for_path(path).is_none()
            && file_name(path) != PACKAGE_MANIFEST
            && !component_source(path, before)
            && !component_source(path, after)
    }

    /// Context admitted for this captured file identity.
    #[must_use]
    pub fn for_source(
        &self,
        path: &ProjectPath,
        identity: Option<rift_core::FileIdentity>,
    ) -> Option<&ResolvedFramework> {
        (self.identities.get(path) == Some(&identity))
            .then(|| self.for_path(path))
            .flatten()
    }

    /// Typed conditions that left framework context unresolved.
    #[must_use]
    pub fn warnings(&self) -> &[ReadWarning] {
        &self.warnings
    }

    /// Parser calls used to resolve component ownership and stylesheet evidence.
    #[must_use]
    pub const fn provider_calls(&self) -> u64 {
        self.provider_calls
    }

    /// Applies framework interpretation after ordinary syntax, preserving any read warning.
    ///
    /// # Errors
    ///
    /// Returns source witness, range, parser, or aggregate syntax-bound failures.
    pub fn apply(
        &self,
        source: SyntaxSource<'_>,
        identity: Option<rift_core::FileIdentity>,
        limits: SyntaxLimits,
        document: SyntaxDocument,
    ) -> Result<(SyntaxDocument, Vec<ReadWarning>, u64), RiftError> {
        self.apply_with_refusal(source, identity, limits, document, |_| {})
    }

    /// Applies framework interpretation and records any syntax facts refused at publication.
    ///
    /// Call once for each source in the publication. Reads return the warning through
    /// [`Self::apply`] without emitting a second publication event.
    ///
    /// # Errors
    /// Returns source witness, range, parser, or aggregate syntax-bound failures.
    pub fn apply_for_publication(
        &self,
        source: SyntaxSource<'_>,
        identity: Option<rift_core::FileIdentity>,
        limits: SyntaxLimits,
        document: SyntaxDocument,
    ) -> Result<(SyntaxDocument, Vec<ReadWarning>, u64), RiftError> {
        self.apply_with_refusal(source, identity, limits, document, |error| {
            rift_tracing::warn!(
                component = "index",
                operation = "index.parse",
                path = source.path.as_str(),
                reason = %error,
                "framework interpretation left out of a file: its syntax facts failed their checks"
            );
        })
    }

    fn apply_with_refusal(
        &self,
        source: SyntaxSource<'_>,
        identity: Option<rift_core::FileIdentity>,
        limits: SyntaxLimits,
        document: SyntaxDocument,
        report: impl FnOnce(&RiftError),
    ) -> Result<(SyntaxDocument, Vec<ReadWarning>, u64), RiftError> {
        let Some(context) = self.for_path(source.path) else {
            return Ok((document, Vec::new(), 0));
        };
        if self.identities.get(source.path) != Some(&identity) {
            return Ok((
                document,
                vec![warning(
                    source.path,
                    SyntaxFramework::Angular,
                    "Framework context belongs to different source bytes; original source is retained.",
                )],
                0,
            ));
        }
        context.apply_with_refusal(source, limits, document, report)
    }

    fn warn(&mut self, path: &ProjectPath, framework: SyntaxFramework, detail: &str) {
        if framework_source(path) {
            self.warnings.push(warning(path, framework, detail));
        }
    }
}

struct FrameworkInputs<'source> {
    identities: BTreeMap<&'source ProjectPath, rift_core::FileDigest>,
    sources: BTreeMap<&'source ProjectPath, &'source str>,
    manifests: BTreeSet<&'source str>,
}

fn warning(path: &ProjectPath, framework: SyntaxFramework, detail: &str) -> ReadWarning {
    ReadWarning::FrameworkContextUnresolved {
        unit: SourceAddress::local_file(path.as_str()).unwrap_or_else(|error| {
            panic!("a nonempty validated project file path must form a source address: {error}")
        }),
        framework,
        detail: detail.to_owned(),
    }
}

fn directory(path: &ProjectPath) -> &str {
    path.as_str()
        .rsplit_once('/')
        .map_or("", |(parent, _)| parent)
}

fn file_name(path: &ProjectPath) -> &str {
    path.as_str().rsplit('/').next().unwrap_or_default()
}

fn extension(path: &ProjectPath) -> &str {
    Path::new(path.as_str())
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default()
}

fn framework_source(path: &ProjectPath) -> bool {
    [
        rift_syntax::ShippedLanguage::Html,
        rift_syntax::ShippedLanguage::Css,
        rift_syntax::ShippedLanguage::JavaScript,
        rift_syntax::ShippedLanguage::TypeScript,
        rift_syntax::ShippedLanguage::TypeScriptTsx,
        rift_syntax::ShippedLanguage::Vue,
        rift_syntax::ShippedLanguage::Svelte,
    ]
    .iter()
    .any(|language| rift_syntax::language::definition(*language).matches_extension(extension(path)))
}

fn component_source(path: &ProjectPath, text: &str) -> bool {
    [
        rift_syntax::ShippedLanguage::TypeScript,
        rift_syntax::ShippedLanguage::TypeScriptTsx,
    ]
    .iter()
    .any(|language| rift_syntax::language::definition(*language).matches_extension(extension(path)))
        && text.contains("@angular/core")
}

fn nearest<'source>(owners: &BTreeSet<&'source str>, path: &ProjectPath) -> Option<&'source str> {
    let mut parent = directory(path);
    loop {
        if let Some(owner) = owners.get(parent) {
            return Some(*owner);
        }
        if parent.is_empty() {
            return None;
        }
        parent = parent.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
}

fn relative_source(source: &ProjectPath, authored: &str) -> Option<ProjectPath> {
    if authored.is_empty()
        || authored.contains('\\')
        || authored.contains(['?', '#'])
        || authored.chars().any(char::is_control)
    {
        return None;
    }
    let mut base = url::Url::parse("https://rift.invalid/root/").ok()?;
    base.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .extend(source.as_str().split('/'));
    let target = base.join(authored).ok()?;
    if target.origin() != base.origin() {
        return None;
    }
    let path = target.path().strip_prefix("/root/")?;
    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    ProjectPath::new(decoded.as_ref()).ok()
}
