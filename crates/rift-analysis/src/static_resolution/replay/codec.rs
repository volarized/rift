//! Checked storage for the owned part of a primary file pass.

use std::io::{self, Write};
use std::sync::Arc;

use rift_core::{
    ContributionReference, DeclarationBinding, ProjectPath, ProviderId, ProviderSymbolId,
    SourceRange, SourceUnitId,
};
use rift_protocol::identity::SymbolAddress;
use rift_provider::{NormalizedGraph, NormalizedTarget};
use rift_syntax::{SYNTAX_PROVIDER_ID, ShippedLanguage};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

use super::askers::Question;
use super::packages::PackageQuestion;
use super::{Entry, File, Index, Source, StaticReplay};
use crate::{StaticReplayArtifact, StaticReplayContext};

// The store keeps the artifact bytes; a damaged payload fails to decode, so the format
// carries no checksum of its own.
const HEADER: &[u8] = b"rift-static-replay";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifact<E, K = Box<RawValue>> {
    analyzer: String,
    path: String,
    source: K,
    paths: Vec<PathWitness<K>>,
    /// What the pass asked the package manifests, when it asked no other table.
    packages: Option<Vec<PackageQuestion>>,
    /// Only the configurations read by this row, including its own file.
    configurations: Vec<(PackageQuestion, serde_json::Value)>,
    entry: E,
}

#[derive(Serialize, Deserialize)]
enum PathWitness<K> {
    Absent,
    Present(K),
}

impl<K: std::ops::Deref<Target = RawValue>, O: std::ops::Deref<Target = RawValue>>
    PartialEq<PathWitness<O>> for PathWitness<K>
{
    fn eq(&self, other: &PathWitness<O>) -> bool {
        match (self, other) {
            (Self::Absent, PathWitness::Absent) => true,
            (Self::Present(left), PathWitness::Present(right)) => left.get() == right.get(),
            _ => false,
        }
    }
}

/// The exact per-file inputs of a stored pass, compared without an aggregate digest.
#[derive(Serialize)]
struct SourceKey {
    identity: rift_core::FileKey,
    language: rift_protocol::read::Language,
    bounds: (u64, u64, u64),
    placement: serde_json::Value,
    framework: Option<serde_json::Value>,
    package_binding_admission: Vec<bool>,
}

struct ArtifactBytes(Vec<u8>);

impl Write for ArtifactBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > StaticReplayArtifact::BYTES_MAX - self.0.len() {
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
    ) -> Option<StaticReplayArtifact> {
        self.encode_with_units(path, self, graph)
    }

    /// The entry and its file witnesses belong to the edited tree. Its
    /// compact declaration claims use the units stamped by the whole tree.
    pub(crate) fn encode_with_units(
        &self,
        path: &ProjectPath,
        stamped: &Self,
        graph: Option<&NormalizedGraph>,
    ) -> Option<StaticReplayArtifact> {
        let source = self.sources.get(path)?.as_ref()?;
        let language = source.facts.upgrade()?;
        let context = self.portable_context(ShippedLanguage::of(language.language()))?;
        let held = self.entries.get(path)?;
        let packages = held.package_questions();
        // An unlisted pass cannot state the per-file compiler options it read.
        if ShippedLanguage::of(language.language()).is_some_and(ShippedLanguage::is_ecmascript)
            && held
                .questions
                .as_slice()
                .iter()
                .any(|question| matches!(question.as_ref(), Question::Unlisted(_)))
        {
            return None;
        }
        let configuration_questions =
            held.questions
                .as_slice()
                .iter()
                .filter_map(|question| match question.as_ref() {
                    Question::Package(
                        question @ (PackageQuestion::Configuration(_)
                        | PackageQuestion::Mapped(_, _)),
                    ) => Some(question.clone()),
                    _ => None,
                });
        let configurations =
            self.configuration_witnesses(path.as_str(), configuration_questions)?;
        let entry = held.portable(source.placement.unit(), stamped, graph)?;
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
            packages,
            configurations,
            entry: entry.as_ref(),
        };
        let mut bytes = ArtifactBytes(HEADER.to_vec());
        serde_json::to_writer(&mut bytes, &artifact).ok()?;
        Some(StaticReplayArtifact {
            context,
            bytes: bytes.0.into(),
        })
    }

    fn configuration_witnesses(
        &self,
        path: &str,
        questions: impl Iterator<Item = PackageQuestion>,
    ) -> Option<Vec<(PackageQuestion, serde_json::Value)>> {
        let Some(context) = self.javascript.as_ref() else {
            return Some(Vec::new());
        };
        let facts = self.sources.get(path)?.as_ref()?.facts.upgrade()?;
        if !ShippedLanguage::of(facts.language()).is_some_and(ShippedLanguage::is_ecmascript) {
            return Some(Vec::new());
        }
        let questions = std::iter::once(PackageQuestion::Configuration(path.into()))
            .chain(questions)
            .collect::<std::collections::BTreeSet<_>>();
        questions
            .into_iter()
            .map(|question| {
                let answer = match &question {
                    PackageQuestion::Configuration(from) => {
                        context.modules.configuration_witness(from)?
                    }
                    PackageQuestion::Mapped(from, specifier) => {
                        context.modules.mapping_witness(from, specifier)?
                    }
                    _ => return None,
                };
                Some((question, answer))
            })
            .collect()
    }

    fn path_witness(&self, path: &str) -> Option<PathWitness<&RawValue>> {
        match self.sources.get(path) {
            None => Some(PathWitness::Absent),
            Some(source) => Some(PathWitness::Present(source.as_ref()?.portable()?)),
        }
    }

    pub(super) fn portable_context(
        &self,
        language: Option<ShippedLanguage>,
    ) -> Option<Arc<StaticReplayContext>> {
        match language {
            Some(
                ShippedLanguage::JavaScript
                | ShippedLanguage::TypeScript
                | ShippedLanguage::TypeScriptTsx,
            ) => self
                .portable_javascript
                .get_or_init(|| {
                    let context = self.javascript.as_ref()?;
                    Some(Arc::new(StaticReplayContext {
                        language: ShippedLanguage::JavaScript,
                        bytes: serde_json::to_vec(&(
                            context.modules.witness(),
                            context.packages.as_ref(),
                        ))
                        .ok()?
                        .into(),
                    }))
                })
                .clone(),
            Some(ShippedLanguage::Rust) => self
                .portable_rust
                .get_or_init(|| {
                    // The stored context names sources and manifests, not the other
                    // placements of a source several crates compile.
                    let context = self.rust.as_ref().filter(|rust| rust.shared.is_empty())?;
                    let manifests = context
                        .manifests
                        .iter()
                        .map(|manifest| (manifest.path().as_str(), manifest.identity()))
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
                    let bytes = serde_json::to_vec(&(
                        manifests,
                        config,
                        context.target.map(crate::RustTarget::triple),
                        bounds,
                        &context.owner,
                        sources,
                    ))
                    .ok()?;
                    Some(Arc::new(StaticReplayContext {
                        language: ShippedLanguage::Rust,
                        bytes: bytes.into(),
                    }))
                })
                .clone(),
            _ => None,
        }
    }
}

impl Source {
    fn portable(&self) -> Option<&RawValue> {
        self.portable
            .get_or_init(|| serde_json::value::to_raw_value(&self.portable_key()?).ok())
            .as_deref()
    }

    fn portable_key(&self) -> Option<SourceKey> {
        let facts = self.facts.upgrade()?;
        let bounds = facts.syntax_limits()?;
        Some(SourceKey {
            identity: self.identity.clone()?,
            language: facts.language().clone(),
            bounds: (
                u64::try_from(bounds.source_bytes_max()).ok()?,
                u64::try_from(bounds.syntax_elements_max()).ok()?,
                u64::try_from(bounds.syntax_depth_max()).ok()?,
            ),
            placement: self.placement.placement_key()?,
            framework: match facts.origin() {
                rift_syntax::SyntaxOrigin::Provider => None,
                rift_syntax::SyntaxOrigin::Framework => {
                    Some(serde_json::to_value(facts.as_ref()).ok()?)
                }
            },
            package_binding_admission: self.package_binding_admission.clone(),
        })
    }
}

pub(super) fn restore(
    bytes: &[u8],
    replay: &StaticReplay,
    index: &Index<'_>,
    file: &File<'_>,
) -> Option<Arc<Entry>> {
    if bytes.len() > StaticReplayArtifact::BYTES_MAX {
        return None;
    }
    let payload = bytes.strip_prefix(HEADER)?;
    let Artifact {
        analyzer,
        path,
        source,
        paths,
        packages,
        configurations,
        mut entry,
    } = serde_json::from_slice::<Artifact<Entry>>(payload).ok()?;
    let document = file.document;
    if !configurations.windows(2).all(|pair| pair[0].0 < pair[1].0)
        || configurations != replay.configuration_witnesses(&path, configurations.iter().map(|(question, _)| question.clone()))?
        || analyzer != env!("RIFT_ANALYZER_REVISION")
        || document.path.as_str() != path
        || replay.path_witness(&path)? != PathWitness::Present(source)
        || !entry.files.windows(2).all(|pair| pair[0] < pair[1])
        || !entry.trees.windows(2).all(|pair| pair[0] < pair[1])
        || !entry
            .trees
            .iter()
            .all(|path| entry.files.binary_search(path).is_ok())
        || !entry
            .targets
            .windows(2)
            .all(|pair| pair[0].reference < pair[1].reference)
        || paths.len() != entry.files.len()
        || !entry.files.iter().zip(paths).all(|(path, expected)| {
            replay
                .path_witness(path)
                .is_some_and(|actual| actual == expected)
        })
        || !entry
            .targets
            .iter_mut()
            .all(|read| Arc::get_mut(read).is_some_and(|read| read.rebind(index)))
        // The facts record the identity key of the source they were parsed from.
        || *document.facts.source_identity()? != entry.primary.source_identity
        || entry.primary.analyzed_sources > 1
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
    entry.list_restored(packages, file.language);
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

fn restore_symbol(value: &str) -> Option<SymbolAddress> {
    SymbolAddress::parse(value).ok()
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
            SourceRange::restore(start, end).ok()?,
        ))
    }
}

pub(super) fn valid_range(source: &str, start: u64, end: u64) -> bool {
    usize::try_from(start)
        .ok()
        .zip(usize::try_from(end).ok())
        .is_some_and(|(start, end)| source.get(start..end).is_some())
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

/// Rows that publications share, stored as a plain list.
pub(super) mod shared_rows {
    use super::{Arc, Deserialize, Deserializer, Serialize, Serializer};

    pub(in crate::static_resolution::replay) fn serialize<T: Serialize, S: Serializer>(
        rows: &Arc<Vec<T>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        rows.as_slice().serialize(serializer)
    }

    pub(in crate::static_resolution::replay) fn deserialize<'de, T, D>(
        deserializer: D,
    ) -> Result<Arc<Vec<T>>, D::Error>
    where
        T: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Vec::deserialize(deserializer).map(Arc::new)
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
    use super::{Deserialize, Deserializer, Serialize, Serializer, SourceRange, invalid};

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
        SourceRange::restore(start, end).map_err(|_| invalid())
    }
}

pub(in crate::static_resolution) mod symbol {
    use super::{
        Deserialize, Deserializer, Serialize, Serializer, SymbolAddress, invalid, restore_symbol,
    };

    pub(in crate::static_resolution) fn serialize<S: Serializer>(
        value: &SymbolAddress,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_str().serialize(s)
    }

    pub(in crate::static_resolution) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<SymbolAddress, D::Error> {
        restore_symbol(&String::deserialize(d)?).ok_or_else(invalid)
    }
}

pub(in crate::static_resolution) mod optional_symbol {
    use super::{
        Deserialize, Deserializer, Serialize, Serializer, SymbolAddress, invalid, restore_symbol,
    };

    #[expect(clippy::ref_option, reason = "Serde passes a reference to the field")]
    pub(in crate::static_resolution) fn serialize<S: Serializer>(
        value: &Option<SymbolAddress>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_ref().map(SymbolAddress::as_str).serialize(s)
    }

    pub(in crate::static_resolution) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<SymbolAddress>, D::Error> {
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
