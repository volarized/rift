//! Effective language and plain-text path selection.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rift_core::{LanguageFileSelection, LanguageFileSelections, TextFileInclusion};
use rift_error::{RiftError, errors};
use rift_syntax::{SyntaxProvider, registry};

use rift_analysis::PathMatcher;

/// One accepted language entry with expanded path patterns.
#[derive(Debug)]
pub struct EffectiveLanguage {
    identity: String,
    enabled: bool,
    include: Vec<String>,
    exclude: Vec<String>,
    stdlib: bool,
    provider: Option<&'static dyn SyntaxProvider>,
    matcher: Option<PathMatcher>,
}

impl EffectiveLanguage {
    /// Exact language identity.
    #[must_use]
    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// Whether matched paths receive language service.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    /// Effective include patterns after shipped defaults expand.
    #[must_use]
    pub fn include(&self) -> &[String] {
        &self.include
    }

    /// Effective exclude patterns.
    #[must_use]
    pub fn exclude(&self) -> &[String] {
        &self.exclude
    }

    /// Whether the dependency context names this language's standard library for the
    /// paths it matches: the `[languages.<name>] stdlib` key, on by default.
    #[must_use]
    pub const fn stdlib(&self) -> bool {
        self.stdlib
    }

    /// Whether this build ships syntax analysis for the language.
    #[must_use]
    pub const fn has_syntax(&self) -> bool {
        self.provider.is_some()
    }

    /// Shipped syntax provider, when this build serves one.
    #[must_use]
    pub fn syntax_provider(&self) -> Option<&'static dyn SyntaxProvider> {
        self.provider
    }

    fn matches(&self, path: &Path) -> bool {
        self.matcher
            .as_ref()
            .is_some_and(|matcher| matcher.includes(path))
    }
}

/// Effective language and plain-text path selection.
#[derive(Debug)]
pub struct WorkspaceLanguagePolicy {
    root: PathBuf,
    languages: Vec<EffectiveLanguage>,
    text: Option<PathMatcher>,
    /// The patterns `text` was compiled from.
    text_include: Vec<String>,
    excluded_lockfiles: BTreeSet<String>,
    frameworks: Vec<rift_protocol::configuration::SyntaxFrameworkConfiguration>,
}

impl WorkspaceLanguagePolicy {
    /// Expands shipped defaults and compiles every configured pattern.
    ///
    /// # Errors
    ///
    /// Returns `RiftError` for invalid patterns or an unshipped
    /// language without a nonempty include list.
    pub fn build(
        root: &Path,
        selections: &LanguageFileSelections,
        text: &TextFileInclusion,
    ) -> Result<Self, RiftError> {
        let mut languages = Vec::new();
        let mut shipped = BTreeSet::new();
        for (definition, provider) in registry::shipped_languages() {
            let identity = definition.shipped().language().identity_segment();
            shipped.insert(identity.clone());
            let configured = selections
                .entries()
                .iter()
                .find(|selection| selection.identity() == identity);
            let enabled = configured.is_none_or(LanguageFileSelection::enabled);
            let stdlib = configured.is_none_or(LanguageFileSelection::stdlib);
            let include = configured
                .and_then(LanguageFileSelection::include)
                .map_or_else(
                    || {
                        definition
                            .extensions()
                            .iter()
                            .map(|extension| format!("**/*.{extension}"))
                            .collect()
                    },
                    <[String]>::to_vec,
                );
            let exclude = configured
                .map(LanguageFileSelection::exclude)
                .map_or_else(Vec::new, <[String]>::to_vec);
            languages.push(Self::entry(
                root,
                identity,
                (enabled, stdlib),
                (include, exclude),
                Some(provider),
            )?);
        }
        for selection in selections.entries() {
            if shipped.contains(selection.identity()) {
                continue;
            }
            let include = selection
                .include()
                .filter(|include| !include.is_empty())
                .ok_or_else(|| {
                    errors::index::workspace_language_include_required()
                        .language(selection.identity())
                        .error()
                })?
                .to_vec();
            languages.push(Self::entry(
                root,
                selection.identity().to_owned(),
                (selection.enabled(), selection.stdlib()),
                (include, selection.exclude().to_vec()),
                None,
            )?);
        }
        languages.sort_by(|left, right| left.identity.cmp(&right.identity));
        let text_inclusion = text;
        let text = (!text.include().is_empty())
            .then(|| PathMatcher::build(root, text.include(), &[]))
            .transpose()?;
        Ok(Self {
            root: root.to_path_buf(),
            languages,
            text,
            text_include: text_inclusion.include().to_vec(),
            excluded_lockfiles: text_inclusion_lockfiles(text_inclusion),
            frameworks: selections.frameworks().to_vec(),
        })
    }

    /// One effective entry: the first pair holds the entry's `enabled` and `stdlib` keys,
    /// the second its effective include and exclude patterns.
    fn entry(
        root: &Path,
        identity: String,
        (enabled, stdlib): (bool, bool),
        (include, exclude): (Vec<String>, Vec<String>),
        provider: Option<&'static dyn SyntaxProvider>,
    ) -> Result<EffectiveLanguage, RiftError> {
        let matcher = (!include.is_empty())
            .then(|| PathMatcher::build(root, &include, &exclude))
            .transpose()?;
        Ok(EffectiveLanguage {
            identity,
            enabled,
            include,
            exclude,
            stdlib,
            provider,
            matcher,
        })
    }

    /// Whether `other` selects the paths of its root as this policy selects the paths of
    /// its own: the same effective language entries, text patterns, left-out lockfiles,
    /// and frameworks. The roots may differ.
    #[must_use]
    pub fn selects_as(&self, other: &Self) -> bool {
        let entry = |language: &'_ EffectiveLanguage| {
            (
                language.identity.clone(),
                language.enabled,
                language.stdlib,
                language.include.clone(),
                language.exclude.clone(),
                language.provider.is_some(),
            )
        };
        self.languages
            .iter()
            .map(entry)
            .eq(other.languages.iter().map(entry))
            && self.text_include == other.text_include
            && self.excluded_lockfiles == other.excluded_lockfiles
            && self.frameworks == other.frameworks
    }

    /// Effective entries in exact identity order.
    #[must_use]
    pub fn languages(&self) -> &[EffectiveLanguage] {
        &self.languages
    }

    /// Selects one exact language for a path.
    ///
    /// # Errors
    ///
    /// Returns `RiftError` when two language entries match.
    pub fn language_for_path(&self, path: &Path) -> Result<Option<&EffectiveLanguage>, RiftError> {
        let path = self.absolute(path);
        let mut matched = self
            .languages
            .iter()
            .filter(|language| language.matches(&path));
        let first = matched.next();
        if let (Some(first), Some(second)) = (first, matched.next()) {
            return errors::index::workspace_language_match_conflict()
                .path(&path)
                .language(format!("{}, {}", first.identity, second.identity))
                .fail();
        }
        Ok(first)
    }

    /// The syntax provider that parses `path`: the shipped provider of the one
    /// enabled language entry claiming it, or `None` when no such entry does.
    ///
    /// # Errors
    ///
    /// Returns `RiftError` when two language entries match `path`.
    pub fn syntax_provider_for(
        &self,
        path: &Path,
    ) -> Result<Option<&'static dyn SyntaxProvider>, RiftError> {
        Ok(self
            .language_for_path(path)?
            .filter(|language| language.enabled)
            .and_then(EffectiveLanguage::syntax_provider))
    }

    /// Which lane one visible path joins.
    ///
    /// An enabled entry with a shipped provider makes the path source. Every
    /// other path falls through to `[search.text]`, so a path an entry claims
    /// while disabled, or one whose language ships no grammar, still reaches
    /// lexical search as plain text.
    ///
    /// # Errors
    ///
    /// Returns `RiftError` when two language entries match `path`.
    pub(crate) fn classifies(&self, path: &Path) -> Result<Option<ClassifiedPath>, RiftError> {
        let path = self.absolute(path);
        if let Some(provider) = self.syntax_provider_for(&path)? {
            return Ok(Some(ClassifiedPath::Source(provider)));
        }
        if path.file_name().and_then(|name| name.to_str()) == Some("package.json")
            || is_workspace_document(path.extension().and_then(|extension| extension.to_str()))
        {
            return Ok(Some(ClassifiedPath::Text));
        }
        Ok(self
            .text
            .as_ref()
            .is_some_and(|matcher| matcher.includes(&path))
            .then_some(ClassifiedPath::Text))
    }

    pub(crate) fn frameworks(
        &self,
    ) -> &[rift_protocol::configuration::SyntaxFrameworkConfiguration] {
        &self.frameworks
    }

    /// Whether the index leaves `path` out of search as a lockfile: its final path segment
    /// is a name `[search.text].excluded_lockfiles` lists.
    ///
    /// The index still reads such a file and records its digests, so an edit to it moves
    /// the workspace and the dependency context reads it again, but no syntax provider
    /// parses it and it stores no row. `Self::classifies` still answers for it, so
    /// `paths.force_include` reaches it for one request.
    #[must_use]
    pub fn excludes_lockfile(&self, path: &Path) -> bool {
        path.file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| self.excluded_lockfiles.contains(name))
    }

    fn absolute(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        }
    }
}

/// The lockfile names one text-file policy leaves out of search, as one lookup set.
fn text_inclusion_lockfiles(text: &TextFileInclusion) -> BTreeSet<String> {
    text.excluded_lockfiles().iter().cloned().collect()
}

/// Whether the extension selects workspace documentation independently of `[search.text]`.
fn is_workspace_document(extension: Option<&str>) -> bool {
    matches!(extension, Some("md" | "markdown" | "mdx" | "rst" | "ipynb"))
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ClassifiedPath {
    Source(&'static dyn SyntaxProvider),
    Text,
}

#[cfg(test)]
mod tests {
    use rift_core::LanguageFileSelections;
    use rift_protocol::configuration::{LanguageConfiguration, WorkspaceConfiguration};

    use super::*;

    fn policy(configuration: &WorkspaceConfiguration) -> WorkspaceLanguagePolicy {
        WorkspaceLanguagePolicy::build(
            Path::new("/workspace"),
            &LanguageFileSelections::from(configuration),
            &TextFileInclusion::from(configuration),
        )
        .expect("language policy")
    }

    #[test]
    fn test_shipped_defaults_select_exact_typescript_dialects() {
        let policy = policy(&WorkspaceConfiguration::default());
        let typescript = policy
            .language_for_path(Path::new("src/main.ts"))
            .expect("selection")
            .expect("typescript");
        let tsx = policy
            .language_for_path(Path::new("src/main.tsx"))
            .expect("selection")
            .expect("tsx");
        assert_eq!(typescript.identity(), "typescript");
        assert_eq!(tsx.identity(), "typescript:tsx");
    }

    #[test]
    fn test_explicit_empty_include_removes_shipped_claim() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.languages.insert(
            "rust".to_owned(),
            rift_protocol::configuration::LanguageConfiguration {
                include: Some(Vec::new()),
                ..Default::default()
            },
        );
        let policy = policy(&configuration);
        assert!(
            policy
                .language_for_path(Path::new("src/lib.rs"))
                .expect("selection")
                .is_none()
        );
    }

    #[test]
    fn test_language_claim_wins_over_text_pattern() {
        let policy = policy(&WorkspaceConfiguration::default());
        assert!(matches!(
            policy
                .classifies(Path::new("README.md"))
                .expect("selection"),
            Some(ClassifiedPath::Source(_))
        ));
    }

    #[test]
    fn test_unshipped_language_requires_nonempty_include() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration
            .languages
            .insert("ruby".to_owned(), LanguageConfiguration::default());
        let error = WorkspaceLanguagePolicy::build(
            Path::new("/workspace"),
            &LanguageFileSelections::from(&configuration),
            &TextFileInclusion::from(&configuration),
        )
        .expect_err("missing include");
        assert_eq!(
            error.slug(),
            errors::index::workspace_language_include_required::SLUG
        );
    }

    /// A misspelled shipped name is a language no build ships, so it meets the
    /// same rule: the entry stands only as an explicit selection with its own
    /// patterns, and the refusal names the key to fix.
    #[test]
    fn test_a_misspelled_shipped_language_name_is_refused_without_patterns() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration
            .languages
            .insert("rustt".to_owned(), LanguageConfiguration::default());
        let error = WorkspaceLanguagePolicy::build(
            Path::new("/workspace"),
            &LanguageFileSelections::from(&configuration),
            &TextFileInclusion::from(&configuration),
        )
        .expect_err("a misspelled shipped name carries no shipped patterns");
        assert_eq!(
            error.slug(),
            errors::index::workspace_language_include_required::SLUG
        );
        assert!(
            error.to_string().contains("rustt"),
            "the refusal names the key: {error}"
        );

        configuration.languages.insert(
            "rustt".to_owned(),
            LanguageConfiguration {
                include: Some(vec![rift_protocol::read::PathPattern(
                    "**/*.rustt".to_owned(),
                )]),
                ..LanguageConfiguration::default()
            },
        );
        let policy = policy(&configuration);
        let rust = policy
            .language_for_path(Path::new("src/lib.rs"))
            .expect("lookup")
            .expect("the shipped Rust entry keeps its own patterns");
        assert_eq!(
            rust.identity(),
            "rust",
            "the misspelled entry claims only what its own patterns name"
        );
        let claimed = policy
            .language_for_path(Path::new("src/main.rustt"))
            .expect("lookup")
            .expect("its own pattern selects it");
        assert_eq!(claimed.identity(), "rustt");
        assert!(!claimed.has_syntax(), "no build ships that grammar");
    }

    #[test]
    fn test_overlapping_language_patterns_report_both_entries() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.languages.insert(
            "rust".to_owned(),
            rift_protocol::configuration::LanguageConfiguration {
                include: Some(vec![rift_protocol::read::PathPattern("src/**".to_owned())]),
                ..Default::default()
            },
        );
        configuration.languages.insert(
            "python".to_owned(),
            rift_protocol::configuration::LanguageConfiguration {
                include: Some(vec![rift_protocol::read::PathPattern(
                    "src/lib.rs".to_owned(),
                )]),
                ..Default::default()
            },
        );
        let policy = policy(&configuration);
        let error = policy
            .language_for_path(Path::new("src/lib.rs"))
            .expect_err("conflict");
        assert_eq!(
            error.slug(),
            errors::index::workspace_language_match_conflict::SLUG
        );
        let message = error.to_string();
        assert!(message.contains("rust") && message.contains("python"));
    }

    /// A pattern the glob engine refuses refuses the whole policy, whether the
    /// entry names a language this build ships or one it does not.
    #[test]
    fn test_an_invalid_include_pattern_refuses_for_a_shipped_and_an_unshipped_language() {
        for identity in ["rust", "ruby"] {
            let mut configuration = WorkspaceConfiguration::default();
            configuration.languages.insert(
                identity.to_owned(),
                LanguageConfiguration {
                    include: Some(vec![rift_protocol::read::PathPattern("[".to_owned())]),
                    ..LanguageConfiguration::default()
                },
            );
            let error = WorkspaceLanguagePolicy::build(
                Path::new("/workspace"),
                &LanguageFileSelections::from(&configuration),
                &TextFileInclusion::from(&configuration),
            )
            .expect_err("an unclosed character class must refuse");
            assert_eq!(
                error.slug(),
                errors::analysis::source_pattern_invalid::SLUG,
                "the {identity} entry names the pattern rule it broke"
            );
        }
    }

    /// The workspace map reports one entry per shipped provider plus
    /// one per configured entry the shipped set does not name, so its
    /// advertised bound has to cover both.
    #[test]
    fn test_every_shipped_provider_fits_the_map_language_bound() {
        use rift_protocol::configuration::LANGUAGES_MAX;
        use rift_protocol::map::MAP_LANGUAGES_MAX;

        let shipped = registry::providers().count();
        assert!(
            shipped + LANGUAGES_MAX <= MAP_LANGUAGES_MAX,
            "the workspace map must carry every effective entry: shipped={shipped}, \
             languages_max={LANGUAGES_MAX}, summaries_max={MAP_LANGUAGES_MAX}"
        );
    }

    /// Under the shipped defaults, a provider extension classifies as source
    /// and every other visible path falls through to the text lane, an
    /// extensionless one included.
    #[test]
    fn test_default_policy_classifies_provider_extensions_as_source_and_the_rest_as_text() {
        let policy = policy(&WorkspaceConfiguration::default());
        for path in ["lib.rs", "readme.md", "config.json", "deploy.yaml"] {
            assert!(
                matches!(
                    policy.classifies(Path::new(path)),
                    Ok(Some(ClassifiedPath::Source(_)))
                ),
                "a shipped provider must claim {path}"
            );
        }
        for path in ["notes.unknown", "justfile", "Dockerfile", "readme.txt"] {
            assert!(
                matches!(
                    policy.classifies(Path::new(path)),
                    Ok(Some(ClassifiedPath::Text))
                ),
                "an unclaimed path must join the text lane: {path}"
            );
        }
    }

    /// `enabled = false` drops syntax facts for the paths an entry claims and
    /// leaves them reachable as plain text, so lexical search still holds them.
    #[test]
    fn test_a_disabled_language_keeps_its_paths_in_the_text_lane() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.languages.insert(
            "rust".to_owned(),
            LanguageConfiguration {
                enabled: false,
                ..LanguageConfiguration::default()
            },
        );
        let policy = policy(&configuration);
        assert!(
            matches!(
                policy.classifies(Path::new("src/lib.rs")),
                Ok(Some(ClassifiedPath::Text))
            ),
            "a disabled entry drops syntax facts, not the file"
        );
    }

    #[test]
    fn test_documentation_extensions_enter_text_lane_without_text_selection() {
        let policy = WorkspaceLanguagePolicy::build(
            Path::new("/workspace"),
            &LanguageFileSelections::default(),
            &TextFileInclusion::new(Vec::new(), TextFileInclusion::default().chunk_bytes_max()),
        )
        .expect("language policy");
        for path in [
            "docs/guide.md",
            "docs/guide.markdown",
            "docs/guide.mdx",
            "docs/guide.rst",
            "notebooks/guide.ipynb",
        ] {
            assert!(
                policy
                    .classifies(Path::new(path))
                    .is_ok_and(|class| matches!(
                        class,
                        Some(ClassifiedPath::Source(_) | ClassifiedPath::Text)
                    )),
                "documentation path must be selected: {path}"
            );
        }
        assert!(
            policy
                .classifies(Path::new("docs/notes.txt"))
                .is_ok_and(|class| class.is_none()),
            "plain text remains controlled by text.include"
        );
    }

    /// An unshipped language selects a process without contributing syntax, so
    /// its paths reach lexical search as plain text.
    #[test]
    fn test_an_unshipped_language_keeps_its_paths_in_the_text_lane() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.languages.insert(
            "ruby".to_owned(),
            LanguageConfiguration {
                include: Some(vec![rift_protocol::read::PathPattern("**/*.rb".to_owned())]),
                ..LanguageConfiguration::default()
            },
        );
        let policy = policy(&configuration);
        assert!(
            matches!(
                policy.classifies(Path::new("src/main.rb")),
                Ok(Some(ClassifiedPath::Text))
            ),
            "a language with no shipped grammar still reaches lexical search"
        );
    }

    /// A bare language and one of its dialects are independent entries: a
    /// pattern set on one leaves the other's shipped patterns standing.
    #[test]
    fn test_a_dialect_inherits_no_matching_from_its_bare_language() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.languages.insert(
            "typescript".to_owned(),
            LanguageConfiguration {
                include: Some(vec![rift_protocol::read::PathPattern(
                    "**/*.mts".to_owned(),
                )]),
                ..LanguageConfiguration::default()
            },
        );
        let policy = policy(&configuration);

        let typescript = policy
            .language_for_path(Path::new("src/main.mts"))
            .expect("lookup")
            .expect("the configured pattern selects typescript");
        assert_eq!(typescript.identity(), "typescript");
        assert!(
            policy
                .language_for_path(Path::new("src/main.ts"))
                .expect("lookup")
                .is_none(),
            "a present include replaces the shipped patterns"
        );
        let tsx = policy
            .language_for_path(Path::new("src/view.tsx"))
            .expect("lookup")
            .expect("the dialect keeps its own shipped patterns");
        assert_eq!(tsx.identity(), "typescript:tsx");
    }

    /// An empty `[languages]` table leaves every shipped provider serving the
    /// extensions it declares.
    #[test]
    fn test_absent_language_table_keeps_every_shipped_provider_and_pattern() {
        let policy = policy(&WorkspaceConfiguration::default());
        for (definition, _provider) in registry::shipped_languages() {
            let identity = definition.shipped().language().identity_segment();
            let entry = policy
                .languages()
                .iter()
                .find(|language| language.identity() == identity)
                .unwrap_or_else(|| panic!("shipped provider {identity} must have an entry"));
            assert!(entry.enabled(), "{identity} must stay enabled");
            assert!(entry.has_syntax(), "{identity} must keep its provider");
            let expected: Vec<String> = definition
                .extensions()
                .iter()
                .map(|extension| format!("**/*.{extension}"))
                .collect();
            assert_eq!(entry.include(), expected, "{identity} keeps its patterns");
            assert!(entry.exclude().is_empty(), "{identity} excludes nothing");
        }
    }
}
