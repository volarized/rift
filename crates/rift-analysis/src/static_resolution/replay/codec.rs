//! Checked storage for the owned part of a primary file pass.

use rift_syntax::ShippedLanguage;
use std::io::{self, Write};
use std::sync::Arc;

use rift_core::{
    ContributionReference, DeclarationBinding, ProjectPath, ProviderId, ProviderSymbolId,
    SourceRange, SourceUnitId,
};
use rift_protocol::identity::SymbolFqdn;
use rift_provider::{NormalizedGraph, NormalizedTarget};
use rift_syntax::SYNTAX_PROVIDER_ID;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{Entry, File, Index, Source, StaticReplay};

/// Maximum encoded bytes of one optional replay row.
pub(crate) const STATIC_REPLAY_BYTES_MAX: usize = 16 << 20;

/// Fetches immutable rows matching the supplied raw resolver context.
pub(crate) type StaticReplaySource<'a> =
    dyn Fn(&ProjectPath, &Arc<str>) -> Option<Arc<[u8]>> + Sync + 'a;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifact<E, K = String> {
    analyzer: String,
    path: String,
    source: K,
    paths: Vec<PathWitness<K>>,
    entry: E,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
enum PathWitness<K = String> {
    Absent,
    Present(K),
}

impl PathWitness {
    fn as_ref(&self) -> PathWitness<&str> {
        match self {
            Self::Absent => PathWitness::Absent,
            Self::Present(key) => PathWitness::Present(key.as_str()),
        }
    }
}

struct ArtifactBytes(Vec<u8>);

impl Write for ArtifactBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > STATIC_REPLAY_BYTES_MAX - self.0.len() {
            return Err(io::Error::other(
                "encoded static replay exceeds the file limit",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl StaticReplay {
    /// Encodes one retained result on demand, including the inputs needed to validate it.
    pub(crate) fn encode_path(
        &self,
        path: &ProjectPath,
        graph: Option<&NormalizedGraph>,
    ) -> Option<(Arc<str>, Vec<u8>)> {
        let source = self.sources.get(path)?.as_ref()?;
        let language = source.facts.upgrade()?;
        let context = self.portable_context(ShippedLanguage::of(language.language()))?;
        let entry = self
            .entries
            .get(path)?
            .portable(source.placement.unit(), self, graph)?;
        let paths = entry
            .files
            .iter()
            .map(|path| self.path_witness(path))
            .collect::<Option<Vec<_>>>()?;
        let artifact = Artifact {
            analyzer: env!("RIFT_ANALYZER_REVISION").to_owned(),
            path: path.as_str().to_owned(),
            source: source.portable()?,
            paths,
            entry: entry.as_ref(),
        };
        let mut bytes = ArtifactBytes(Vec::new());
        serde_json::to_writer(&mut bytes, &artifact).ok()?;
        Some((Arc::clone(context), bytes.0))
    }

    fn path_witness(&self, path: &str) -> Option<PathWitness<&str>> {
        match self.sources.get(path) {
            None => Some(PathWitness::Absent),
            Some(source) => Some(PathWitness::Present(source.as_ref()?.portable()?)),
        }
    }

    pub(super) fn portable_context(&self, language: Option<ShippedLanguage>) -> Option<&Arc<str>> {
        match language? {
            language if language.is_ecmascript() => self
                .portable_javascript
                .get_or_init(|| {
                    let context = self.javascript.as_ref()?;
                    serde_json::to_string(&(context.modules.witness(), &context.owners))
                        .ok()
                        .map(Arc::from)
                })
                .as_ref(),
            ShippedLanguage::Rust => self
                .portable_rust
                .get_or_init(|| {
                    let context = self.rust.as_ref()?;
                    let manifests = context
                        .manifests
                        .iter()
                        .map(|(path, digest)| (path.as_str(), digest))
                        .collect::<Vec<_>>();
                    let config = context
                        .configuration
                        .as_ref()
                        .map(|(path, flags)| (path.as_str(), flags));
                    let syntax = context.syntax;
                    let bounds = (
                        syntax.source_bytes_max(),
                        syntax.syntax_elements_max(),
                        syntax.syntax_depth_max(),
                    );
                    let sources = self
                        .rust_paths
                        .iter()
                        .map(|path| {
                            Some((path.as_str(), self.sources.get(path)?.as_ref()?.portable()?))
                        })
                        .collect::<Option<Vec<_>>>()?;
                    serde_json::to_string(&(
                        manifests,
                        config,
                        context.target.map(crate::RustTarget::triple),
                        bounds,
                        &context.owner,
                        sources,
                    ))
                    .ok()
                    .map(Arc::from)
                })
                .as_ref(),
            _ => None,
        }
    }
}

impl Source {
    fn portable(&self) -> Option<&str> {
        self.portable
            .get_or_init(|| {
                // Captured file identity, parser inputs, and placement determine reuse.
                let facts = self.facts.upgrade()?;
                let limits = facts.syntax_limits()?;
                let placement = self.placement.placement_key()?;
                serde_json::to_string(&(
                    &self.content.key,
                    facts.language(),
                    (
                        limits.source_bytes_max(),
                        limits.syntax_elements_max(),
                        limits.syntax_depth_max(),
                    ),
                    placement,
                    &self.package_binding_admission,
                ))
                .ok()
            })
            .as_deref()
    }
}

pub(super) fn restore(
    bytes: &[u8],
    replay: &StaticReplay,
    index: &Index<'_>,
    file: &File<'_>,
    budget: usize,
) -> Option<Arc<Entry>> {
    if bytes.len() > STATIC_REPLAY_BYTES_MAX {
        return None;
    }
    let Artifact {
        analyzer,
        path,
        source,
        paths,
        mut entry,
    } = serde_json::from_slice::<Artifact<Entry>>(bytes).ok()?;
    let document = file.document;
    if analyzer != env!("RIFT_ANALYZER_REVISION")
        || document.path.as_str() != path
        || replay.path_witness(&path)? != PathWitness::Present(source.as_str())
        || !entry.budget_matches(budget)
        || entry.budget > super::super::FileWork::CAPTURED.max(file)
        || entry.used > entry.budget
        || (entry.exhausted && entry.used != entry.budget)
        || entry.files.len().saturating_add(entry.targets.len()) > super::READS_MAX
        || !entry.files.windows(2).all(|pair| pair[0] < pair[1])
        || !entry
            .targets
            .windows(2)
            .all(|pair| pair[0].reference < pair[1].reference)
        || paths.len() != entry.files.len()
        || !entry
            .files
            .iter()
            .zip(paths)
            .all(|(path, expected)| replay.path_witness(path) == Some(expected.as_ref()))
        || !entry
            .targets
            .iter_mut()
            .all(|read| Arc::get_mut(read).is_some_and(|read| read.rebind(index)))
        // The facts record the identity key of the source they were parsed from.
        || *document.facts.source_identity()? != entry.primary.source_identity
        || entry.primary.analyzed_sources > 1
        || entry.primary.unresolved_sites > entry.budget
        || entry
            .primary
            .edge_calls
            .as_ref()
            .is_some_and(|coverage| &coverage.language != document.facts.language())
        || !entry
            .primary
            .valid(document.source, document.placement.unit(), &entry.targets)
    {
        return None;
    }
    entry.measure();
    (entry.bytes <= super::RETAINED_BYTES_MAX).then(|| Arc::new(entry))
}

#[derive(Serialize, Deserialize)]
struct StoredReference(String, String);

impl StoredReference {
    fn of(reference: &ContributionReference) -> Self {
        Self(
            reference.provider().as_str().to_owned(),
            reference.symbol().as_str().to_owned(),
        )
    }

    fn restore(self) -> Option<ContributionReference> {
        let Self(provider, symbol) = self;
        if provider != SYNTAX_PROVIDER_ID {
            return None;
        }
        Some(ContributionReference::new(
            ProviderId::new(provider).ok()?,
            ProviderSymbolId::new(symbol).ok()?,
        ))
    }
}

#[derive(Serialize, Deserialize)]
enum StoredTarget {
    Symbol(String),
    Contribution(StoredReference),
}

impl StoredTarget {
    fn of(target: &NormalizedTarget) -> Self {
        match target {
            NormalizedTarget::Symbol(symbol) => Self::Symbol(symbol.as_str().to_owned()),
            NormalizedTarget::Contribution(reference) => {
                Self::Contribution(StoredReference::of(reference))
            }
        }
    }

    fn restore(self) -> Option<NormalizedTarget> {
        match self {
            Self::Symbol(symbol) => Some(NormalizedTarget::Symbol(restore_symbol(&symbol)?)),
            Self::Contribution(reference) => {
                Some(NormalizedTarget::Contribution(reference.restore()?))
            }
        }
    }
}

fn restore_symbol(value: &str) -> Option<SymbolFqdn> {
    SymbolFqdn::parse(value).ok()
}

#[derive(Serialize, Deserialize)]
struct StoredBinding(String, u64, u64);

impl StoredBinding {
    fn of(binding: &DeclarationBinding) -> Self {
        Self(
            binding.unit().to_string(),
            binding.range().start(),
            binding.range().end(),
        )
    }

    fn restore(self) -> Option<DeclarationBinding> {
        let Self(unit, start, end) = self;
        Some(DeclarationBinding::new(
            unit.parse::<SourceUnitId>().ok()?,
            restore_range(start, end)?,
        ))
    }
}

pub(super) fn valid_range(source: &str, start: u64, end: u64) -> bool {
    usize::try_from(start)
        .ok()
        .zip(usize::try_from(end).ok())
        .is_some_and(|(start, end)| source.get(start..end).is_some())
}

fn restore_range(start: u64, end: u64) -> Option<SourceRange> {
    if start == 0 && end == 0 {
        Some(SourceRange::empty())
    } else {
        SourceRange::new(start, end).ok()
    }
}

fn invalid<E: serde::de::Error>() -> E {
    E::custom("invalid static replay payload")
}

pub(in crate::static_resolution) mod binding {
    use super::{
        DeclarationBinding, Deserialize, Deserializer, Serialize, Serializer, StoredBinding,
        invalid,
    };

    pub(in crate::static_resolution) fn serialize<S: Serializer>(
        value: &DeclarationBinding,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        StoredBinding::of(value).serialize(s)
    }

    pub(in crate::static_resolution) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<DeclarationBinding, D::Error> {
        StoredBinding::deserialize(d)?.restore().ok_or_else(invalid)
    }
}

pub(in crate::static_resolution) mod optional_binding {
    use super::{
        DeclarationBinding, Deserialize, Deserializer, Serialize, Serializer, StoredBinding,
        invalid,
    };

    #[expect(clippy::ref_option, reason = "Serde passes a reference to the field")]
    pub(in crate::static_resolution) fn serialize<S: Serializer>(
        value: &Option<DeclarationBinding>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_ref().map(StoredBinding::of).serialize(s)
    }

    pub(in crate::static_resolution) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<DeclarationBinding>, D::Error> {
        Option::<StoredBinding>::deserialize(d)?
            .map(|value| value.restore().ok_or_else(invalid))
            .transpose()
    }
}

pub(super) mod range {
    use super::{
        Deserialize, Deserializer, Serialize, Serializer, SourceRange, invalid, restore_range,
    };

    pub(in crate::static_resolution) fn serialize<S: Serializer>(
        value: &SourceRange,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        (value.start(), value.end()).serialize(s)
    }

    pub(in crate::static_resolution) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<SourceRange, D::Error> {
        let (start, end) = <(u64, u64)>::deserialize(d)?;
        restore_range(start, end).ok_or_else(invalid)
    }
}

pub(in crate::static_resolution) mod symbol {
    use super::{
        Deserialize, Deserializer, Serialize, Serializer, SymbolFqdn, invalid, restore_symbol,
    };

    pub(in crate::static_resolution) fn serialize<S: Serializer>(
        value: &SymbolFqdn,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_str().serialize(s)
    }

    pub(in crate::static_resolution) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<SymbolFqdn, D::Error> {
        restore_symbol(&String::deserialize(d)?).ok_or_else(invalid)
    }
}

pub(in crate::static_resolution) mod optional_symbol {
    use super::{
        Deserialize, Deserializer, Serialize, Serializer, SymbolFqdn, invalid, restore_symbol,
    };

    #[expect(clippy::ref_option, reason = "Serde passes a reference to the field")]
    pub(in crate::static_resolution) fn serialize<S: Serializer>(
        value: &Option<SymbolFqdn>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_ref().map(SymbolFqdn::as_str).serialize(s)
    }

    pub(in crate::static_resolution) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<SymbolFqdn>, D::Error> {
        Option::<String>::deserialize(d)?
            .map(|value| restore_symbol(&value).ok_or_else(invalid))
            .transpose()
    }
}

pub(super) mod normalized_target {
    use super::{
        Deserialize, Deserializer, NormalizedTarget, Serialize, Serializer, StoredTarget, invalid,
    };

    pub(in crate::static_resolution) fn serialize<S: Serializer>(
        value: &NormalizedTarget,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        StoredTarget::of(value).serialize(s)
    }

    pub(in crate::static_resolution) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<NormalizedTarget, D::Error> {
        StoredTarget::deserialize(d)?.restore().ok_or_else(invalid)
    }
}

pub(super) mod contribution_reference {
    use super::{
        ContributionReference, Deserialize, Deserializer, Serialize, Serializer, StoredReference,
        invalid,
    };

    pub(in crate::static_resolution) fn serialize<S: Serializer>(
        value: &ContributionReference,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        StoredReference::of(value).serialize(s)
    }

    pub(in crate::static_resolution) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<ContributionReference, D::Error> {
        StoredReference::deserialize(d)?
            .restore()
            .ok_or_else(invalid)
    }
}

pub(super) mod graph_read {
    use super::{
        DeclarationBinding, Deserialize, Deserializer, NormalizedTarget, Serialize, Serializer,
        StoredBinding, StoredTarget, invalid,
    };

    #[expect(clippy::ref_option, reason = "Serde passes a reference to the field")]
    pub(in crate::static_resolution) fn serialize<S: Serializer>(
        value: &Option<(NormalizedTarget, DeclarationBinding)>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .as_ref()
            .map(|(target, binding)| (StoredTarget::of(target), StoredBinding::of(binding)))
            .serialize(s)
    }

    pub(in crate::static_resolution) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<(NormalizedTarget, DeclarationBinding)>, D::Error> {
        Option::<(StoredTarget, StoredBinding)>::deserialize(d)?
            .map(|(target, binding)| {
                let target = target.restore().ok_or_else(invalid)?;
                let binding = binding.restore().ok_or_else(invalid)?;
                Ok((target, binding))
            })
            .transpose()
    }
}
