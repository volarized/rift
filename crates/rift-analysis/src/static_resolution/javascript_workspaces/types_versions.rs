//! Ordered TypeScript version redirects in a package manifest.

use serde::{Deserialize, Deserializer, de};
use std::{fmt, marker::PhantomData};

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(super) struct Ordered<T>(pub(super) Vec<(String, T)>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Ordered<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Visitor<T> {
            type Value = Ordered<T>;
            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("ordered package paths")
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(Ordered(entries))
            }
        }
        deserializer.deserialize_map(Visitor(PhantomData))
    }
}

pub(super) type Paths = Ordered<Vec<String>>;
pub(super) type Versions = Ordered<Paths>;

pub(super) fn read(source: &str) -> Versions {
    #[derive(Deserialize)]
    struct Package {
        #[serde(rename = "typesVersions", default)]
        versions: Versions,
    }
    serde_json::from_str::<Package>(source)
        .map(|p| p.versions)
        .unwrap_or_default()
}

impl Versions {
    /// TypeScript selects the first matching version range, then its most specific path.
    pub(super) fn redirect(&self, version: &str, name: &str) -> Option<Vec<String>> {
        let paths = &self
            .0
            .iter()
            .find(|(range, _)| super::ranges::typescript_satisfies(version, range))?
            .1;
        let selected = paths
            .0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, targets)| (targets, None))
            .or_else(|| {
                // TypeScript chooses the longest prefix, keeping the first tie.
                let mut selected = None;
                let mut longest = None;
                for (key, targets) in &paths.0 {
                    let Some((prefix, suffix)) = key.split_once('*') else {
                        continue;
                    };
                    if suffix.contains('*') || longest.is_some_and(|length| prefix.len() <= length)
                    {
                        continue;
                    }
                    if let Some(matched) = name
                        .strip_prefix(prefix)
                        .and_then(|part| part.strip_suffix(suffix))
                    {
                        longest = Some(prefix.len());
                        selected = Some((targets, Some(matched)));
                    }
                }
                selected
            })?;
        Some(
            selected
                .0
                .iter()
                .map(|target| match selected.1 {
                    Some(matched) if !matched.is_empty() => target.replacen('*', matched, 1),
                    _ => target.clone(),
                })
                .collect(),
        )
    }

    pub(super) fn bytes(&self) -> usize {
        self.0.capacity() * std::mem::size_of::<(String, Paths)>()
            + self
                .0
                .iter()
                .map(|(range, paths)| {
                    range.capacity()
                        + paths.0.capacity() * std::mem::size_of::<(String, Vec<String>)>()
                        + paths
                            .0
                            .iter()
                            .map(|(key, targets)| {
                                key.capacity()
                                    + targets.capacity() * std::mem::size_of::<String>()
                                    + targets.iter().map(String::capacity).sum::<usize>()
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}
