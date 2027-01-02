//! Candidate selection and source metadata for exact symbol reads.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    identity::{SourceAddress, SymbolAddress},
    read::{Documentation, ExactKind, Language, Pagination, Signature, SymbolKind, SymbolOrigin},
};

use super::SYMBOL_MAX_RESULTS;

/// Complete resolver facts distinguishing candidates that can share source bytes.
#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(
    try_from = "BTreeMap<String, String>",
    into = "BTreeMap<String, String>"
)]
pub struct SymbolBinding(BTreeMap<String, String>);

impl SymbolBinding {
    /// Accepts nonempty resolver fact names and values.
    ///
    /// # Errors
    /// Refuses empty names or values and control characters.
    pub fn new(facts: BTreeMap<String, String>) -> Result<Self, &'static str> {
        let valid = facts.iter().all(|(key, value)| {
            [key, value]
                .iter()
                .all(|value| !value.is_empty() && !value.chars().any(char::is_control))
        });
        if !valid {
            return Err("candidate binding has an empty fact or a control character");
        }
        Ok(Self(facts))
    }

    /// Complete resolver facts, compared together when selecting a candidate.
    #[must_use]
    pub const fn facts(&self) -> &BTreeMap<String, String> {
        &self.0
    }

    /// Whether no additional resolver facts distinguish this candidate.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl TryFrom<BTreeMap<String, String>> for SymbolBinding {
    type Error = &'static str;
    fn try_from(value: BTreeMap<String, String>) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<SymbolBinding> for BTreeMap<String, String> {
    fn from(value: SymbolBinding) -> Self {
        value.0
    }
}

impl JsonSchema for SymbolBinding {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SymbolBinding".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        <BTreeMap<String, String>>::json_schema(generator)
    }
}

/// Source metadata included by an exact symbol read.
#[derive(
    Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, JsonSchema, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SymbolSourceInclude {
    /// Callable forms supplied by each selected source.
    Signatures,
    /// Documentation supplied by each selected source, including fileless sources.
    Documentation,
}

/// Selects contributions before grouping and source paging.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolCandidatesParams {
    /// Public language-qualified symbol address.
    pub fqdn: SymbolAddress,
    /// Selected commit, release or served tree. Omitted reads the current publication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<crate::revision::Revision>,
    /// Selects one source or every contribution in one file when its range is omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceAddress>,
    /// Complete binding returned by a previous candidate read. Partial bindings do not match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<SymbolBinding>,
    /// Source metadata to include. Omitted requests addresses and language alone.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub include: BTreeSet<SymbolSourceInclude>,
    /// Sources per page, at most 10,000.
    #[serde(default = "super::default_max_results")]
    #[schemars(range(min = 1_u64, max = SYMBOL_MAX_RESULTS))]
    pub max_results: u64,
    /// One-based source page. Selection and bounds precede paging.
    #[serde(default = "super::default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
}

/// Accepts a one-based `page` and a `max_results` from 1 to [`SYMBOL_MAX_RESULTS`] before a
/// symbol or edge read selects anything.
///
/// # Errors
/// Returns `read_invalid` naming `page` or `max_results` when either is 0, and
/// `read_limit_exceeded` when `max_results` exceeds [`SYMBOL_MAX_RESULTS`].
pub fn check_page(page: u64, max_results: u64) -> Result<(), rift_error::RiftError> {
    use rift_error::errors::server;
    if page == 0 {
        return server::read_invalid()
            .field("page")
            .violation("pages start at 1")
            .fail();
    }
    if max_results == 0 {
        return server::read_invalid()
            .field("max_results")
            .violation(format!("a page lists 1 to {SYMBOL_MAX_RESULTS} sources"))
            .fail();
    }
    if max_results > SYMBOL_MAX_RESULTS {
        return server::read_limit_exceeded()
            .field("max_results")
            .limit(SYMBOL_MAX_RESULTS)
            .observed(max_results)
            .fail();
    }
    Ok(())
}

impl SymbolCandidatesParams {
    /// Accepts `page` from 1 and `max_results` from 1 to [`SYMBOL_MAX_RESULTS`].
    ///
    /// # Errors
    /// Refuses a page outside these bounds as [`check_page`] does.
    pub fn check_page(&self) -> Result<(), rift_error::RiftError> {
        check_page(self.page, self.max_results)
    }

    /// Whether a candidate at `defined`, holding `sources`, answers this request: the requested
    /// address, or another address of the same name in the same language that the requested
    /// release itself defines, as `alloc` defines what `std` re-exports. A different address
    /// is answered only when the request names a release and every source's package or
    /// runtime is exactly that release.
    #[must_use]
    pub fn defines(&self, defined: &SymbolAddress, sources: &[SymbolSource]) -> bool {
        if defined == &self.fqdn {
            return true;
        }
        let Some(release) = self.revision.as_ref().filter(|revision| {
            matches!(
                revision.point(),
                crate::revision::RevisionPoint::Release(..)
            )
        }) else {
            return false;
        };
        defined.language() == self.fqdn.language()
            && defined.qualified_path().last() == self.fqdn.qualified_path().last()
            && !sources.is_empty()
            && sources.iter().all(|source| {
                let origin = &source.origin;
                let held = match (&origin.package, &origin.runtime) {
                    (Some(package), None) => package.release(),
                    (None, Some(runtime)) => runtime.release(),
                    _ => return false,
                };
                held.is_ok_and(|held| &held == release)
            })
    }

    /// Whether this source agrees with every explicit source selector and optional range.
    #[must_use]
    pub fn accepts_source(&self, source: &SourceAddress) -> bool {
        self.source_matches(source, false)
    }

    /// Whether a source retained by a candidate answer agrees with the source selector.
    #[must_use]
    pub fn accepts_retained_source(&self, source: &SourceAddress) -> bool {
        self.source_matches(source, true)
    }

    /// Whether `count` items under `pagination` form exactly the page this request selects.
    #[must_use]
    pub fn accepts_page(&self, pagination: &Pagination, count: usize) -> bool {
        self.page > 0
            && (1..=SYMBOL_MAX_RESULTS).contains(&self.max_results)
            && pagination == &Pagination::new(self.page, self.max_results, pagination.total)
            && u64::try_from(count).ok()
                == Some(
                    pagination
                        .total
                        .saturating_sub(u64::try_from(pagination.offset()).unwrap_or(u64::MAX))
                        .min(self.max_results),
                )
    }

    /// Whether a selected source agrees with a retained source.
    #[must_use]
    pub fn accepts_selected_source(selected: &SourceAddress, source: &SourceAddress) -> bool {
        Self::selected_source_matches(selected, source, false)
    }

    fn source_matches(&self, source: &SourceAddress, resolved_reference: bool) -> bool {
        self.source.as_ref().is_none_or(|selected| {
            Self::selected_source_matches(selected, source, resolved_reference)
        })
    }

    fn selected_source_matches(
        selected: &SourceAddress,
        source: &SourceAddress,
        resolved_reference: bool,
    ) -> bool {
        selected.namespace() == source.namespace()
            && selected.target() == source.target()
            && [
                "project",
                "worktree",
                "submodule",
                "profile",
                "revision",
                "cached",
                "registry",
                "package",
                "artifact",
                "runtime",
                "host",
                "repository",
            ]
            .iter()
            .all(|key| {
                selected.selector(key).is_none_or(|value| {
                    source.selector(key) == Some(value)
                        || (matches!(*key, "project" | "worktree")
                            && value == "local"
                            && source.selector(key).is_none()
                            && selected.namespace() == crate::identity::SourceNamespace::Local)
                        || (resolved_reference
                            && *key == "revision"
                            && selected.namespace() == crate::identity::SourceNamespace::Local
                            && crate::revision::Revision::parse(value).is_ok_and(|revision| {
                                matches!(
                                    revision.point(),
                                    crate::revision::RevisionPoint::Reference(_)
                                )
                            })
                            && source.selector(key).is_some_and(|commit| {
                                crate::revision::Revision::commit(commit).is_ok()
                            }))
                })
            })
            && selected
                .range()
                .is_none_or(|range| source.range() == Some(range))
    }
}

/// Logical fields of one independent candidate.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateSymbol {
    /// Public address shared by this read's candidates.
    pub fqdn: SymbolAddress,
    /// Provider-established display name.
    pub name: String,
    /// Provider-established declaration kind.
    pub kind: ExactKind,
    /// Portable symbol categories supplied by the provider.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<SymbolKind>,
}

/// One contribution's origin, language and requested metadata, independent of byte availability.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolSource {
    /// Exact source range or provider-established fileless origin.
    pub uri: SourceAddress,
    /// Source language, including its dialect when present.
    pub language: Language,
    /// Established source owner and source kind.
    pub origin: SymbolOrigin,
    /// One-based line where the source's range begins, when its bytes are served.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_u64))]
    pub line: Option<u64>,
    /// How widely the declaration is visible, in the language's own terms, such as `pub`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 128))]
    pub visibility: Option<String>,
    /// Requested callable forms in their authored syntax languages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<Signature>,
    /// Requested documentation in its authored markup.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub documentation: Vec<Documentation>,
    /// The first lines of the code of a local source, from the served file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// The number of lines of the code of a local source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_u64))]
    pub lines: Option<u64>,
}

/// Language-established contributions belonging to one independent candidate.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolCandidate {
    /// Logical fields of this candidate.
    pub symbol: CandidateSymbol,
    /// Complete resolver facts when the source addresses alone do not select this candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<SymbolBinding>,
    /// Selected contributions, including metadata for fileless origins.
    pub sources: Vec<SymbolSource>,
}

/// The package or standard library a symbol belongs to when Rift cannot read its declaration.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolLibrary {
    /// The package or standard library name, such as `anyhow` or `rust`.
    #[schemars(length(min = 1, max = crate::dependencies::PACKAGE_NAME_CHARS_MAX))]
    pub name: String,
    /// The version the dependency context names, such as `1.98.0`, or its version
    /// requirement, such as `~1.98`. Absent when no file states it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub version: Option<String>,
}

impl std::fmt::Display for SymbolLibrary {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.name)?;
        if let Some(version) = &self.version {
            write!(formatter, " {version}")?;
        }
        Ok(())
    }
}

/// The file or folder a symbol address points into, when Rift has no permission to open it, or
/// the `Cargo.toml` with a syntax error that can hide the name of its crate.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UnreadablePlace {
    /// Whether a file or a whole folder cannot be read.
    pub kind: UnreadablePlaceKind,
    /// Its path in the project.
    pub path: String,
    /// The line of the syntax error in a `Cargo.toml`. Without it, Rift has no permission to open
    /// the file or folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    /// Other unreadable manifests that could name the same crate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_manifests: Vec<String>,
}

/// What an [`UnreadablePlace`] is.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnreadablePlaceKind {
    /// One file.
    File,
    /// A folder with all that it holds.
    Folder,
}

impl UnreadablePlaceKind {
    /// The word for it in a sentence.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Folder => "folder",
        }
    }
}

impl UnreadablePlace {
    /// Why a place without a `line` cannot be opened.
    pub const REASON: &'static str = "permission denied";
}

impl std::fmt::Display for UnreadablePlace {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (kind, path) = (self.kind.as_str(), &self.path);
        if !self.other_manifests.is_empty() {
            write!(
                formatter,
                "several unreadable manifests could name the crate: {path}"
            )?;
            if let Some(line) = self.line {
                write!(formatter, " (syntax error at line {line})")?;
            } else {
                write!(formatter, " ({})", Self::REASON)?;
            }
            for other in &self.other_manifests {
                write!(formatter, ", {other}")?;
            }
            return Ok(());
        }
        if let Some(line) = self.line {
            return write!(formatter, "{kind} {path} has a syntax error at line {line}");
        }
        write!(
            formatter,
            "{kind} {path} cannot be opened: {}",
            Self::REASON
        )
    }
}

/// Candidates of one requested symbol address.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolCandidatesResult {
    /// Requested public symbol address.
    pub fqdn: SymbolAddress,
    /// Independent candidates in deterministic order.
    #[schemars(length(max = SYMBOL_MAX_RESULTS))]
    pub candidates: Vec<SymbolCandidate>,
    /// Source page and source total after source and full binding selection.
    pub pagination: Pagination,
    /// The project uses this address without a readable declaration. Only a local read
    /// knows the uses of the project.
    #[serde(skip)]
    pub undeclared: bool,
    /// The package or standard library a symbol belongs to when Rift cannot read its declaration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<SymbolLibrary>,
    /// What keeps Rift from checking whether the symbol exists: the file or folder the address
    /// points into, when Rift has no permission to open it, or the `Cargo.toml` with a syntax
    /// error that can hide the name of its crate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable: Option<UnreadablePlace>,
    /// The served symbols whose addresses come closest to a requested address that does not
    /// exist, nearest first. Empty when the address has a candidate, names a library Rift
    /// does not read, or has an `unreadable` place.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = SYMBOL_CLOSEST_MAX))]
    pub closest: Vec<SymbolAddress>,
}

/// Most closest addresses one missing symbol answers.
pub const SYMBOL_CLOSEST_MAX: usize = 2;

impl SymbolCandidatesResult {
    /// Checks the selected address, complete binding, source metadata and source page.
    #[must_use]
    pub fn is_valid_for_request(&self, request: &SymbolCandidatesParams) -> bool {
        let Self {
            fqdn,
            candidates,
            pagination,
            undeclared,
            library,
            unreadable,
            closest,
        } = self;
        fqdn == &request.fqdn
            && (!undeclared || (pagination.total == 0 && closest.is_empty()))
            && (library.is_none() || candidates.is_empty())
            && (unreadable.is_none() || (candidates.is_empty() && library.is_none()))
            && (closest.is_empty()
                || (candidates.is_empty() && library.is_none() && unreadable.is_none()))
            && closest.len() <= SYMBOL_CLOSEST_MAX
            && request.accepts_page(
                pagination,
                candidates
                    .iter()
                    .map(|candidate| candidate.sources.len())
                    .sum(),
            )
            && candidates.iter().all(|candidate| {
                request.defines(&candidate.symbol.fqdn, &candidate.sources)
                    && request.binding.as_ref().is_none_or(|binding| {
                        candidate
                            .binding
                            .as_ref()
                            .unwrap_or(&SymbolBinding::default())
                            == binding
                    })
                    && !candidate.sources.is_empty()
                    && candidate.sources.iter().all(|source| {
                        request.accepts_retained_source(&source.uri)
                            && (request.include.contains(&SymbolSourceInclude::Signatures)
                                || source.signatures.is_empty())
                            && (request
                                .include
                                .contains(&SymbolSourceInclude::Documentation)
                                || source.documentation.is_empty())
                    })
            })
    }

    /// Pages the sources of `candidates`, in order, by the request's page and
    /// `max_results`. A candidate whose sources span two pages appears on both with the
    /// sources of each page; the total counts sources.
    #[must_use]
    pub fn source_page(request: &SymbolCandidatesParams, candidates: Vec<SymbolCandidate>) -> Self {
        let total = candidates
            .iter()
            .map(|candidate| candidate.sources.len())
            .sum::<usize>();
        let pagination = Pagination::new(request.page, request.max_results, total as u64);
        let mut skipped = pagination.offset();
        let mut remaining = usize::try_from(request.max_results).unwrap_or(usize::MAX);
        let mut page = Vec::new();
        for mut candidate in candidates {
            let count = candidate.sources.len();
            if skipped >= count {
                skipped -= count;
                continue;
            }
            if remaining == 0 {
                break;
            }
            let taken = (count - skipped).min(remaining);
            candidate.sources = candidate
                .sources
                .into_iter()
                .skip(skipped)
                .take(taken)
                .collect();
            skipped = 0;
            remaining -= taken;
            page.push(candidate);
        }
        Self {
            fqdn: request.fqdn.clone(),
            candidates: page,
            pagination,
            undeclared: false,
            library: None,
            unreadable: None,
            closest: Vec::new(),
        }
    }
}

impl get_size2::GetSize for SymbolBinding {
    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        crate::retained_map_material(
            &self.0,
            tracker,
            get_size2::GetSize::get_heap_size_with_tracker,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_pages_round_trip_with_their_schema() {
        let schema = serde_json::to_value(schemars::schema_for!(SymbolCandidatesResult))
            .expect("candidate schema");
        let validator = jsonschema::validator_for(&schema).expect("candidate validator");
        let address = "rift://symbol/typescript/app#parse";
        {
            let value = serde_json::json!({"fqdn":address,"candidates":[],"pagination":{"page":1,"pages":0,"max_results":10,"total":0}});
            assert!(validator.is_valid(&value), "{value}");
            let decoded: SymbolCandidatesResult =
                serde_json::from_value(value.clone()).expect("strict candidate result");
            assert_eq!(serde_json::to_value(decoded).expect("wire result"), value);
        }
    }

    /// A candidate of `count` sources, each one byte of `path`.
    fn candidate(name: &str, path: &str, count: u64) -> SymbolCandidate {
        serde_json::from_value(serde_json::json!({
            "symbol": {"fqdn": "rift://symbol/typescript/app#parse", "name": name, "kind": "function"},
            "sources": (0..count).map(|start| serde_json::json!({
                "uri": format!("rift://source?namespace=local&path={path}#{start}-{}", start + 1),
                "language": "typescript",
                "origin": {"source_kind": "authored"}
            })).collect::<Vec<_>>()
        }))
        .expect("candidate")
    }

    #[test]
    fn source_pages_continue_over_candidates_without_overlap() {
        let mut request: SymbolCandidatesParams = serde_json::from_value(
            serde_json::json!({"fqdn": "rift://symbol/typescript/app#parse", "max_results": 4}),
        )
        .expect("request");
        let candidates = vec![
            candidate("first", "a.ts", 3),
            candidate("second", "b.ts", 3),
        ];
        let mut read = Vec::new();
        for page in 1..=3 {
            request.page = page;
            let answer = SymbolCandidatesResult::source_page(&request, candidates.clone());
            assert!(answer.is_valid_for_request(&request), "{answer:?}");
            let SymbolCandidatesResult {
                candidates: paged,
                pagination,
                ..
            } = answer;
            assert_eq!(pagination, Pagination::new(page, 4, 6));
            read.push(
                paged
                    .iter()
                    .map(|candidate| (candidate.symbol.name.clone(), candidate.sources.len()))
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(
            read,
            [
                vec![("first".to_owned(), 3), ("second".to_owned(), 1)],
                vec![("second".to_owned(), 2)],
                Vec::new(),
            ]
        );
    }

    /// A one-source candidate answering `request` at `defined`, owned by `origin`.
    fn defined_at(defined: &str, origin: &serde_json::Value) -> SymbolCandidate {
        serde_json::from_value(serde_json::json!({
            "symbol": {"fqdn": defined, "name": "Vec", "kind": "struct"},
            "sources": [{
                "uri": "rift://source?namespace=local&path=a.rs#0-1",
                "language": "rust",
                "origin": origin
            }]
        }))
        .expect("candidate")
    }

    fn release_request(revision: &str) -> SymbolCandidatesParams {
        serde_json::from_value(serde_json::json!({
            "fqdn": "rift://symbol/rust/std/vec#Vec",
            "revision": revision
        }))
        .expect("request")
    }

    fn answer_of(request: &SymbolCandidatesParams, candidate: SymbolCandidate) -> bool {
        SymbolCandidatesResult::source_page(request, vec![candidate]).is_valid_for_request(request)
    }

    #[test]
    fn a_defining_address_of_the_requested_release_is_accepted() {
        let request = release_request("pkg:stdlib/rust@1.98.1");
        let runtime = |version: &str| serde_json::json!({"location": "stdlib", "runtime": {"runtime": "rust", "version": version}, "source_kind": "authored"});
        assert!(answer_of(
            &request,
            defined_at("rift://symbol/rust/alloc/vec#Vec", &runtime("1.98.1"))
        ));
        assert!(!answer_of(
            &request,
            defined_at("rift://symbol/rust/alloc/vec#Vec", &runtime("1.98.0"))
        ));
    }

    #[test]
    fn a_same_name_symbol_of_another_package_is_refused() {
        let request = release_request("pkg:stdlib/rust@1.98.1");
        let package = serde_json::json!({"location": "dependency", "package": {"manager": "cargo", "registry": "crates.io", "name": "other", "version": "1.98.1"}, "source_kind": "authored"});
        assert!(!answer_of(
            &request,
            defined_at("rift://symbol/rust/other/vec#Vec", &package)
        ));
        let unreleased: SymbolCandidatesParams =
            serde_json::from_value(serde_json::json!({"fqdn": "rift://symbol/rust/std/vec#Vec"}))
                .expect("request");
        assert!(!answer_of(
            &unreleased,
            defined_at("rift://symbol/rust/alloc/vec#Vec", &package)
        ));
    }

    #[test]
    fn binding_validation_accepts_complete_fact_maps_and_refuses_empty_facts() {
        let facts = (0..1_000)
            .map(|index| (format!("input{index}"), "x".repeat(100)))
            .collect::<BTreeMap<_, _>>();
        let accepted = SymbolBinding::new(facts.clone()).expect("complete facts");
        assert_eq!(accepted.facts(), &facts);
        let json = serde_json::to_value(&accepted).expect("wire binding");
        assert_eq!(
            serde_json::from_value::<SymbolBinding>(json).expect("binding round trip"),
            accepted
        );
        for (key, value) in [("", "value"), ("key", ""), ("key", "line\nfeed")] {
            assert!(SymbolBinding::new(BTreeMap::from([(key.into(), value.into())])).is_err());
        }
    }
}
