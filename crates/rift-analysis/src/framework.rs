//! Package and component context for source-bound framework syntax.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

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
    identities: BTreeMap<ProjectPath, rift_core::FileKey>,
    warnings: Vec<ReadWarning>,
    provider_calls: u64,
    /// What each source states by itself, for the sources that state anything: a changed
    /// tree reads its changed sources and joins them with these.
    stated: BTreeMap<ProjectPath, Arc<StatedFramework>>,
    explicit: Arc<[SyntaxFrameworkConfiguration]>,
    selections: Arc<Selections>,
    limits: SyntaxLimits,
}

/// What one source states about frameworks: its explicit selections and the templates its
/// own components name. Which files those templates are depends on the rest of the tree.
#[derive(Debug, Default)]
struct StatedFramework {
    /// An explicit selection makes the source an Angular template.
    angular: bool,
    /// More than one explicit selection matches.
    contested: bool,
    /// The component syntax exceeds the configured bounds.
    oversized: bool,
    templates: Vec<AngularTemplate>,
}

impl StatedFramework {
    fn targets<'a>(&'a self, component: &'a ProjectPath) -> impl Iterator<Item = ProjectPath> + 'a {
        self.templates.iter().filter_map(move |template| {
            let AngularTemplate::External { path } = template else {
                return None;
            };
            let target = relative_source(component, path)?;
            is_template(&target).then_some(target)
        })
    }
}

/// The explicit selections with their compiled patterns.
#[derive(Debug, Default)]
struct Selections(Vec<(bool, PathMatcher)>);

impl Selections {
    fn new(explicit: &[SyntaxFrameworkConfiguration]) -> Result<Self, RiftError> {
        explicit
            .iter()
            .filter(|selection| !selection.include.is_empty())
            .map(|selection| {
                let include = selection
                    .include
                    .iter()
                    .map(|pattern| pattern.0.clone())
                    .collect::<Vec<_>>();
                PathMatcher::build(Path::new("."), &include, &[])
                    .map(|matcher| (selection.angular, matcher))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Self)
    }

    /// Whether the one selection of `path` makes it a template, and whether several match.
    fn select(&self, path: &ProjectPath) -> (bool, bool) {
        let mut selected = self
            .0
            .iter()
            .filter(|(_, matcher)| matcher.includes(Path::new(path.as_str())))
            .map(|(angular, _)| *angular);
        let first = selected.next();
        let contested = selected.next().is_some();
        (
            !contested && first == Some(true) && is_template(path),
            contested,
        )
    }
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

impl FrameworkContext {
    /// Files that can determine ownership of an edited template in a partial tree.
    /// Package boundaries matter even when the component itself did not change.
    pub fn template_inputs<'a>(
        mut changed: impl Iterator<Item = &'a str>,
        files: impl Iterator<Item = &'a str>,
    ) -> impl Iterator<Item = &'a str> {
        let needed = changed.any(template_path);
        files.take_while(move |_| needed).filter(|path| {
            component_path(path) || path.rsplit('/').next() == Some(PACKAGE_MANIFEST)
        })
    }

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
    ) -> Result<Self, RiftError> {
        let configuration = rift_protocol::configuration::SyntaxConfiguration {
            frameworks: explicit.to_vec(),
            ..rift_protocol::configuration::SyntaxConfiguration::default()
        };
        if let Some(violation) = configuration.violation() {
            return Err(rift_core::configuration_violation_error(&violation));
        }
        if cancelled() {
            return errors::index::workspace_cancelled().fail();
        }
        let selections = Arc::new(Selections::new(explicit)?);
        let sources = sources
            .iter()
            .map(|source| (source.path(), *source))
            .collect::<BTreeMap<_, _>>();
        let mut answer = Self {
            explicit: Arc::from(explicit),
            selections,
            limits,
            ..Self::default()
        };
        for source in sources.values() {
            if !framework_source(source.path()) {
                continue;
            }
            if cancelled() {
                return errors::index::workspace_cancelled().fail();
            }
            answer.read(*source, None)?;
        }
        answer.join(&|path| sources.get(path).copied());
        Ok(answer)
    }

    /// Whether this context was resolved under these selections and bounds.
    #[must_use]
    pub fn resolved_under(
        &self,
        explicit: &[SyntaxFrameworkConfiguration],
        limits: SyntaxLimits,
    ) -> bool {
        self.explicit.as_ref() == explicit && self.limits == limits
    }

    /// A new tree under the same settings, without any of the checkout's sources.
    fn empty_tree(&self) -> Self {
        Self {
            explicit: Arc::clone(&self.explicit),
            selections: Arc::clone(&self.selections),
            limits: self.limits,
            ..Self::default()
        }
    }

    /// Resolves one file with the compiled patterns and the external template
    /// ownership established in the file's own tree. A complete parse of the same
    /// source can supply the component declarations.
    ///
    /// # Errors
    /// Returns parser failures or cancellation.
    pub fn resolve_file(
        &self,
        source: PackageSource<'_>,
        owned: bool,
        parsed: Option<&SyntaxDocument>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, RiftError> {
        if cancelled() {
            return errors::index::workspace_cancelled().fail();
        }
        let mut answer = self.empty_tree();
        if framework_source(source.path()) {
            answer.read(source, parsed)?;
            if owned && is_template(source.path()) {
                answer
                    .files
                    .entry(source.path().clone())
                    .or_default()
                    .angular = true;
            }
            answer.join(&|path| (path == source.path()).then_some(source));
        }
        Ok(answer)
    }

    /// The context of a tree that differs from the one this context was resolved over in
    /// the `changed` paths alone, or `None` while none of them bears on it.
    ///
    /// `source` answers for the changed tree. Only changed sources are parsed.
    ///
    /// # Errors
    ///
    /// Returns invalid path selection, source-bound parser failure, or cancellation.
    pub fn updated<'tree>(
        &self,
        changed: &BTreeSet<ProjectPath>,
        source: &dyn Fn(&ProjectPath) -> Option<PackageSource<'tree>>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<Self>, RiftError> {
        let mut answer = self.empty_tree();
        answer.stated.clone_from(&self.stated);
        let mut moved = false;
        for path in changed.iter().filter(|path| framework_source(path)) {
            if cancelled() {
                return errors::index::workspace_cancelled().fail();
            }
            moved |= answer.stated.remove(path).is_some() || self.files.contains_key(path);
            if let Some(source) = source(path) {
                answer.read(source, None)?;
                moved |= answer.stated.contains_key(path);
            }
        }
        // A template or a package that comes or goes moves what unchanged components own.
        moved |= !self.stated.is_empty()
            && changed
                .iter()
                .any(|path| is_template(path) || file_name(path) == PACKAGE_MANIFEST);
        moved |= self.identities.iter().any(|(path, identity)| {
            source(path).and_then(PackageSource::identity) != Some(identity)
        });
        if !moved {
            return Ok(None);
        }
        answer.join(source);
        Ok(Some(answer))
    }

    /// Reads what one framework source states by itself.
    fn read(
        &mut self,
        source: PackageSource<'_>,
        parsed: Option<&SyntaxDocument>,
    ) -> Result<(), RiftError> {
        let path = source.path();
        let (angular, contested) = self.selections.select(path);
        let mut stated = StatedFramework {
            angular,
            contested,
            ..StatedFramework::default()
        };
        if !contested && Self::component_source(path, source.text()) {
            self.read_components(source, &mut stated, parsed)?;
        }
        if stated.angular || stated.contested || stated.oversized || !stated.templates.is_empty() {
            self.stated.insert(path.clone(), Arc::new(stated));
        }
        Ok(())
    }

    fn read_components(
        &mut self,
        source: PackageSource<'_>,
        stated: &mut StatedFramework,
        parsed: Option<&SyntaxDocument>,
    ) -> Result<(), RiftError> {
        let path = source.path();
        let Some(provider) =
            rift_syntax::registry::provider_for_extension(extension(path.as_str()))
        else {
            return Ok(());
        };
        let source = SyntaxSource {
            path,
            text: source.text(),
            identity: source.identity(),
        };
        let fresh;
        let document = if let Some(document) = parsed.filter(|document| {
            document.path() == path
                && document.language() == provider.language()
                && source.identity.is_some()
                && document.facts().source_identity() == source.identity
                && document.facts().syntax_limits() == Some(self.limits)
        }) {
            document
        } else {
            self.provider_calls += 1;
            fresh = match provider.analyze(source, self.limits) {
                Ok(document) => document,
                Err(error)
                    if matches!(
                        error.slug(),
                        errors::syntax::source_too_large::SLUG
                            | errors::syntax::too_many_syntax_elements::SLUG
                            | errors::syntax::too_deep::SLUG
                            | errors::syntax::facts_count_exceeded::SLUG
                            | errors::syntax::facts_depth_exceeded::SLUG
                            | errors::syntax::facts_source_too_large::SLUG
                            | errors::syntax::facts_text_exceeded::SLUG
                    ) =>
                {
                    stated.oversized = true;
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            &fresh
        };
        stated.templates = rift_syntax::angular_components(source, document)
            .into_iter()
            .flat_map(|component| component.templates)
            .collect();
        Ok(())
    }

    /// Joins what the sources state over the tree `source` answers for.
    fn join<'tree>(&mut self, source: &dyn Fn(&ProjectPath) -> Option<PackageSource<'tree>>) {
        let stated = std::mem::take(&mut self.stated);
        for (path, stated) in &stated {
            if stated.contested {
                self.warn(
                    path,
                    SyntaxFramework::Angular,
                    "More than one explicit framework context matches this source.",
                );
                continue;
            }
            if stated.oversized {
                self.warn(path, SyntaxFramework::Angular, "Angular component syntax exceeded its configured bounds; original source is retained.");
            }
            let mut templates = Vec::new();
            for template in &stated.templates {
                match template {
                    AngularTemplate::Inline { range } => templates.push(*range),
                    AngularTemplate::External { path: authored } => {
                        match owned_template(source, path, authored) {
                            Some(target) => {
                                self.files.entry(target).or_default().angular = true;
                            }
                            None => self.warn(path, SyntaxFramework::Angular, "Angular template source is missing or outside its component package."),
                        }
                    }
                    AngularTemplate::Unresolved { .. } => self.warn(path, SyntaxFramework::Angular, "Angular template expression is dynamic or escaped; original source is retained."),
                }
            }
            templates.sort_by_key(|range| range.start);
            if stated.angular || !templates.is_empty() {
                let file = self.files.entry(path.clone()).or_default();
                file.angular |= stated.angular;
                file.templates = templates;
            }
        }
        self.files
            .retain(|path, _| !stated.get(path).is_some_and(|stated| stated.contested));
        self.identities = self
            .files
            .keys()
            .filter_map(|path| Some((path.clone(), source(path)?.identity()?.clone())))
            .collect();
        self.stated = stated;
    }

    /// The paths an interpretation applies to.
    pub fn paths(&self) -> impl Iterator<Item = &ProjectPath> {
        self.files.keys()
    }

    /// Every source that holds an Angular component with each template file it names, whether
    /// the tree holds that file or not.
    pub fn component_templates(&self) -> impl Iterator<Item = (&ProjectPath, ProjectPath)> {
        self.stated.iter().flat_map(|(component, stated)| {
            stated
                .targets(component)
                .map(move |target| (component, target))
        })
    }

    /// The external templates named in one file, including targets outside its package
    /// or missing in the current tree.
    pub fn templates_of<'a>(
        &'a self,
        component: &'a ProjectPath,
    ) -> impl Iterator<Item = ProjectPath> + 'a {
        self.stated
            .get(component)
            .into_iter()
            .flat_map(move |stated| stated.targets(component))
    }

    /// Whether a source can state component ownership.
    #[must_use]
    pub fn component_source(path: &ProjectPath, text: &str) -> bool {
        component_path(path.as_str()) && text.contains("@angular/core")
    }

    /// Whether an external template can be selected at this path.
    #[must_use]
    pub fn template_path(path: &ProjectPath) -> bool {
        is_template(path)
    }

    /// The interpretation of a template under these selections and the given ownership.
    #[must_use]
    pub fn angular_template(&self, path: &ProjectPath, owned: bool) -> bool {
        let (angular, contested) = self.selections.select(path);
        !contested && (angular || owned)
    }

    /// Manifests whose presence would put the component and the template in
    /// different packages. A shared ancestor cannot separate them.
    pub fn separating_manifests<'a>(
        component: &'a ProjectPath,
        template: &'a ProjectPath,
    ) -> impl Iterator<Item = ProjectPath> + 'a {
        let one_side = |path: &'a str, other: &'a str| {
            path.match_indices('/').filter_map(move |(end, _)| {
                let folder = &path[..=end];
                if other.starts_with(folder) {
                    return None;
                }
                ProjectPath::new(format!("{folder}{PACKAGE_MANIFEST}")).ok()
            })
        };
        one_side(component.as_str(), template.as_str())
            .chain(one_side(template.as_str(), component.as_str()))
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
            && !Self::component_source(path, before)
            && !Self::component_source(path, after)
    }

    /// Context admitted for this captured file identity.
    #[must_use]
    pub fn for_source(
        &self,
        path: &ProjectPath,
        identity: Option<&rift_core::FileKey>,
    ) -> Option<&ResolvedFramework> {
        (identity.is_some() && self.identities.get(path) == identity)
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
        limits: SyntaxLimits,
        document: SyntaxDocument,
    ) -> Result<(SyntaxDocument, Vec<ReadWarning>, u64), RiftError> {
        self.apply_with_refusal(source, limits, document, |_| {})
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
        limits: SyntaxLimits,
        document: SyntaxDocument,
    ) -> Result<(SyntaxDocument, Vec<ReadWarning>, u64), RiftError> {
        self.apply_with_refusal(source, limits, document, |error| {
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
        limits: SyntaxLimits,
        document: SyntaxDocument,
        report: impl FnOnce(&RiftError),
    ) -> Result<(SyntaxDocument, Vec<ReadWarning>, u64), RiftError> {
        let Some(context) = self.for_path(source.path) else {
            return Ok((document, Vec::new(), 0));
        };
        if source.identity.is_none() || self.identities.get(source.path) != source.identity {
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

fn warning(path: &ProjectPath, framework: SyntaxFramework, detail: &str) -> ReadWarning {
    ReadWarning::FrameworkContextUnresolved {
        unit: SourceAddress::local_file(path.as_str()).unwrap_or_else(|error| {
            panic!("a nonempty validated project file path must form a source address: {error}")
        }),
        framework,
        detail: detail.to_owned(),
    }
}

fn file_name(path: &ProjectPath) -> &str {
    path.as_str().rsplit('/').next().unwrap_or_default()
}

fn extension(path: &str) -> &str {
    Path::new(path)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default()
}

/// Whether an Angular component can own `path` as its external template.
fn is_template(path: &ProjectPath) -> bool {
    template_path(path.as_str())
}

fn template_path(path: &str) -> bool {
    ["html", "htm"]
        .iter()
        .any(|claimed| claimed.eq_ignore_ascii_case(extension(path)))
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
    .any(|language| {
        rift_syntax::language::definition(*language).matches_extension(extension(path.as_str()))
    })
}

fn component_path(path: &str) -> bool {
    [
        rift_syntax::ShippedLanguage::TypeScript,
        rift_syntax::ShippedLanguage::TypeScriptTsx,
    ]
    .iter()
    .any(|language| rift_syntax::language::definition(*language).matches_extension(extension(path)))
}

/// The template file `authored` names from `component`, when the tree holds it in the
/// component's own package.
fn owned_template<'tree>(
    source: &dyn Fn(&ProjectPath) -> Option<PackageSource<'tree>>,
    component: &ProjectPath,
    authored: &str,
) -> Option<ProjectPath> {
    let target = relative_source(component, authored)?;
    (is_template(&target)
        && source(&target).is_some()
        && !FrameworkContext::separating_manifests(component, &target)
            .any(|manifest| source(&manifest).is_some()))
    .then_some(target)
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
