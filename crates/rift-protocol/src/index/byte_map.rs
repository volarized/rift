//! Coordinates of a decoded Python unit. The original source address never changes.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{PackageSourceUnit, TextRange};

/// An ASCII-compatible single-byte codec used by a decoded source.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub enum SourceEncoding {
    /// ISO 8859-1, including its C1 control characters.
    #[serde(rename = "iso-8859-1")]
    Latin1,
    /// Windows code page 1252.
    #[serde(rename = "windows-1252")]
    Windows1252,
}

/// Maps UTF-8 byte boundaries to original file bytes, even beyond a retained prefix.
/// Each continuation byte adds one byte to the UTF-8 representation.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceByteMap {
    /// Encoding of the file before decoding.
    pub encoding: SourceEncoding,
    /// Length of the complete file before decoding.
    pub original_bytes: u64,
    /// One bit per decoded byte, set for UTF-8 continuation bytes.
    pub continuations: Vec<u32>,
    /// Cumulative continuation count at the start of each group of 16 words.
    pub ranks: Vec<u64>,
}

impl SourceByteMap {
    /// Upper bound for the retained allocation and its compact JSON representation.
    #[must_use]
    pub fn charged_bytes(&self) -> u64 {
        160u64
            .saturating_add((self.continuations.len() as u64).saturating_mul(15))
            .saturating_add((self.ranks.len() as u64).saturating_mul(29))
    }

    /// Checks the index and the retained prefix, including its final boundary.
    #[must_use]
    pub fn matches_prefix(&self, text: &str) -> bool {
        let mut count = 0u64;
        if self.ranks.len() != self.continuations.len().div_ceil(16) {
            return false;
        }
        let mut previous = 0u64;
        for (i, &word) in self.continuations.iter().enumerate() {
            if i % 16 == 0 && self.ranks[i / 16] != count {
                return false;
            }
            count += u64::from(word.count_ones());
            let bits = (u64::from(word) << 2) | previous;
            if bits & (bits >> 1) & (bits >> 2) != 0 || (i == 0 && word & 1 != 0) {
                return false;
            }
            previous = u64::from(word >> 30);
        }
        let Some(length) = self.original_bytes.checked_add(count) else {
            return false;
        };
        if length.div_ceil(32) != self.continuations.len() as u64
            || length < text.len() as u64
            || (length % 32 != 0
                && self
                    .continuations
                    .last()
                    .is_some_and(|word| word >> (length % 32) != 0))
        {
            return false;
        }
        self.original_offset(text.len() as u64).is_some()
            && text.bytes().enumerate().all(|(i, byte)| {
                (byte & 0xc0 == 0x80) == (self.continuations[i / 32] & (1 << (i % 32)) != 0)
            })
    }

    fn original_offset(&self, offset: u64) -> Option<u64> {
        let index = usize::try_from(offset / 32).ok()?;
        let bit = 1u32 << (offset % 32);
        if index > self.continuations.len() {
            return None;
        }
        let word = self.continuations.get(index).copied().unwrap_or_default();
        if word & bit != 0 {
            return None;
        }
        let group = index.saturating_sub(usize::from(index == self.continuations.len())) / 16;
        let mut skipped = self.ranks.get(group).copied().unwrap_or_default();
        for word in &self.continuations[group * 16..index] {
            skipped = skipped.checked_add(u64::from(word.count_ones()))?;
        }
        skipped = skipped.checked_add(u64::from((word & (bit - 1)).count_ones()))?;
        let original = offset.checked_sub(skipped)?;
        (original <= self.original_bytes).then_some(original)
    }

    /// Returns the analysis range of an original file interval.
    #[must_use]
    pub fn decoded_range(&self, range: &TextRange) -> Option<TextRange> {
        let offset = |original: u64| {
            if original > self.original_bytes {
                return None;
            }
            let mut left = 0usize;
            let mut right = self.ranks.len();
            while left < right {
                let mid = left + (right - left) / 2;
                if (mid as u64 * 512).checked_sub(self.ranks[mid])? <= original {
                    left = mid + 1;
                } else {
                    right = mid;
                }
            }
            let group = left.saturating_sub(1);
            let mut at = group as u64 * 512;
            let mut remaining = original
                .checked_sub(at.checked_sub(self.ranks.get(group).copied().unwrap_or_default())?)?;
            for &word in self.continuations.iter().skip(group * 16) {
                let heads = u64::from(word.count_zeros());
                if remaining < heads {
                    let mut starts = !word;
                    for _ in 0..remaining {
                        starts &= starts - 1;
                    }
                    return Some(at + u64::from(starts.trailing_zeros()));
                }
                remaining -= heads;
                at += 32;
            }
            (remaining == 0).then_some(at)
        };
        (range.start <= range.end).then_some(TextRange {
            start: offset(range.start)?,
            end: offset(range.end)?,
        })
    }

    /// Converts a decoded range to the corresponding half-open range in the file.
    /// A range splitting a character or outside the file has no image.
    #[must_use]
    pub fn original_range(&self, range: &TextRange) -> Option<TextRange> {
        if range.start > range.end {
            return None;
        }
        Some(TextRange {
            start: self.original_offset(range.start)?,
            end: self.original_offset(range.end)?,
        })
    }
}

impl PackageSourceUnit {
    /// Converts a published UTF-8 byte range to original source bytes.
    #[must_use]
    pub fn original_range(&self, range: &TextRange) -> Option<TextRange> {
        if let Some(map) = &self.utf8_to_original {
            return map.original_range(range);
        }
        (range.start <= range.end
            && (!self.source_complete || range.end <= self.source.len() as u64))
            .then(|| range.clone())
    }
}
