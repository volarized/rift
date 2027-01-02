//! Version ranges as npm, Yarn and Bun read them, which differ from those of Cargo: a bare
//! version is that version alone, a space joins comparators, and `||` joins ranges.

mod compiler;

/// TypeScript's compiler range rules include prereleases and reject npm-only spellings.
pub(super) fn typescript_satisfies(version: &str, range: &str) -> bool {
    compiler::satisfies(version, range)
}

use semver::{BuildMetadata, Prerelease, Version};

const ALTERNATIVE: &str = "||";
const HYPHEN: &str = "-";

/// The comparison a written version starts with. A longer sign stands before the one it
/// starts with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sign {
    AtLeast,
    AtMost,
    Above,
    Below,
    Caret,
    Tilde,
    Equal,
}

impl Sign {
    const WRITTEN: [(&'static str, Self); 8] = [
        (">=", Self::AtLeast),
        ("<=", Self::AtMost),
        (">", Self::Above),
        ("<", Self::Below),
        ("^", Self::Caret),
        ("~>", Self::Tilde),
        ("~", Self::Tilde),
        ("=", Self::Equal),
    ];

    /// The sign `text` starts with, and the text behind it.
    fn split(text: &str) -> (Self, &str) {
        Self::WRITTEN
            .iter()
            .find_map(|&(written, sign)| Some((sign, text.strip_prefix(written)?)))
            .unwrap_or((Self::Equal, text))
    }
}

/// A version of which the last parts can be missing or stand for any number.
struct Partial {
    major: Option<u64>,
    minor: Option<u64>,
    patch: Option<u64>,
    prerelease: Prerelease,
}

impl Partial {
    fn parse(text: &str) -> Option<Self> {
        let text = text.strip_prefix('v').unwrap_or(text);
        let text = text.split_once('+').map_or(text, |(version, _)| version);
        let (numbers, prerelease) = text.split_once('-').unwrap_or((text, ""));
        let mut parts = numbers.split('.').map(|part| match part {
            "" | "*" | "x" | "X" => Some(None),
            part => part.parse::<u64>().ok().map(Some),
        });
        let mut next = || parts.next().unwrap_or(Some(None));
        let (major, minor, patch) = (next()?, next()?, next()?);
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor: major.and(minor),
            patch: major.and(minor).and(patch),
            prerelease: Prerelease::new(prerelease).ok()?,
        })
    }

    /// The version with zeros for its missing parts.
    fn least(&self) -> Version {
        Version {
            major: self.major.unwrap_or(0),
            minor: self.minor.unwrap_or(0),
            patch: self.patch.unwrap_or(0),
            pre: if self.patch.is_some() {
                self.prerelease.clone()
            } else {
                Prerelease::EMPTY
            },
            build: BuildMetadata::EMPTY,
        }
    }

    /// The first version past all that start with the written parts, or `None` where no part
    /// is written.
    fn past(&self) -> Option<Version> {
        let major = self.major?;
        match (self.minor, self.patch) {
            (None, _) => next_version(major.checked_add(1)?, 0, 0),
            (Some(minor), None) => next_version(major, minor.checked_add(1)?, 0),
            (Some(minor), Some(patch)) => next_version(major, minor, patch.checked_add(1)?),
        }
    }

    /// The first version `^` leaves out: another first part that is not zero.
    fn past_caret(&self) -> Option<Version> {
        match (self.major?, self.minor, self.patch) {
            (0, Some(0), Some(_)) => self.past(),
            (0, Some(minor), _) => next_version(0, minor.checked_add(1)?, 0),
            (major, ..) => next_version(major.checked_add(1)?, 0, 0),
        }
    }

    /// The first version `~` leaves out: another minor version where one is written.
    fn past_tilde(&self) -> Option<Version> {
        let major = self.major?;
        match self.minor {
            Some(minor) => next_version(major, minor.checked_add(1)?, 0),
            None => next_version(major.checked_add(1)?, 0, 0),
        }
    }
}

/// The least version with these numbers, which stands before its own prereleases.
fn next_version(major: u64, minor: u64, patch: u64) -> Option<Version> {
    let mut version = Version::new(major, minor, patch);
    version.pre = Prerelease::new("0").ok()?;
    Some(version)
}

/// The versions from `least` on, up to `most` or below `below`.
#[derive(Default)]
struct Bounds {
    above: Vec<Version>,
    least: Vec<Version>,
    most: Vec<Version>,
    below: Vec<Version>,
}

impl Bounds {
    /// Adds one comparator. `None` where no version fits it or it cannot be read.
    fn add(&mut self, sign: Sign, version: &Partial) -> Option<()> {
        let is_whole = version.patch.is_some();
        match sign {
            // `>1` leaves out every version of 1.
            Sign::Above if is_whole => self.above.push(version.least()),
            Sign::Above => {
                let mut next = version.past()?;
                next.pre = Prerelease::EMPTY;
                self.least.push(next);
            }
            Sign::AtLeast => self.least.push(version.least()),
            Sign::Below => {
                version.major?;
                let least = version.least();
                self.below.push(if is_whole {
                    least
                } else {
                    next_version(least.major, least.minor, least.patch)?
                });
            }
            Sign::AtMost if is_whole => self.most.push(version.least()),
            Sign::AtMost => self.below.extend(version.past()),
            Sign::Equal if is_whole => {
                self.least.push(version.least());
                self.most.push(version.least());
            }
            Sign::Equal => self.between(version, version.past()),
            Sign::Caret => self.between(version, version.past_caret()),
            Sign::Tilde => self.between(version, version.past_tilde()),
        }
        Some(())
    }

    fn between(&mut self, version: &Partial, below: Option<Version>) {
        // Any version fits a part that is not written, and so no bound stands for it.
        if version.major.is_some() {
            self.least.push(version.least());
            self.below.extend(below);
        }
    }

    fn contain(&self, version: &Version) -> bool {
        // A prerelease fits only next to a prerelease of the same version.
        let is_named = version.pre.is_empty()
            || [&self.above, &self.least, &self.most, &self.below]
                .into_iter()
                .flatten()
                .any(|bound| {
                    !bound.pre.is_empty()
                        && (bound.major, bound.minor, bound.patch)
                            == (version.major, version.minor, version.patch)
                });
        is_named
            && self.above.iter().all(|bound| version > bound)
            && self.least.iter().all(|bound| version >= bound)
            && self.most.iter().all(|bound| version <= bound)
            && self.below.iter().all(|bound| version < bound)
    }
}

/// Whether `version` fits `range`. A range that cannot be read fits none.
pub(super) fn satisfies(version: &str, range: &str) -> bool {
    let Ok(mut version) = Version::parse(version.trim_start_matches(['v', '='])) else {
        return false;
    };
    version.build = BuildMetadata::EMPTY;
    let mut fits = false;
    for alternative in range.split(ALTERNATIVE) {
        match read(alternative) {
            Alternative::Within(bounds) => fits |= bounds.contain(&version),
            Alternative::Nothing => {}
            Alternative::Unreadable => return false,
        }
    }
    fits
}

enum Alternative {
    Within(Bounds),
    /// No version fits it.
    Nothing,
    Unreadable,
}

fn read(alternative: &str) -> Alternative {
    let words = alternative.split_whitespace().collect::<Vec<_>>();
    let mut bounds = Bounds::default();
    if let [from, HYPHEN, to] = words[..] {
        let (Some(from), Some(to)) = (Partial::parse(from), Partial::parse(to)) else {
            return Alternative::Unreadable;
        };
        let _ = bounds.add(Sign::AtLeast, &from);
        let _ = bounds.add(Sign::AtMost, &to);
        return Alternative::Within(bounds);
    }
    let mut words = words.into_iter();
    while let Some(word) = words.next() {
        let (sign, written) = Sign::split(word);
        // A sign can stand apart from its version.
        let written = if written.is_empty() {
            words.next().unwrap_or_default()
        } else {
            written
        };
        let Some(version) = Partial::parse(written) else {
            return Alternative::Unreadable;
        };
        if bounds.add(sign, &version).is_none() {
            return Alternative::Nothing;
        }
    }
    Alternative::Within(bounds)
}

#[cfg(test)]
mod tests {
    use super::satisfies;

    /// The expected answers are those of the `semver` package npm itself uses.
    #[test]
    fn a_range_holds_the_versions_npm_takes_for_it() {
        for (range, version, expected) in [
            ("*", "1.2.3", true),
            ("", "1.2.3", true),
            ("*", "1.2.3-beta.1", false),
            ("1.2.3", "1.2.3", true),
            ("=1.2.3", "1.2.3", true),
            ("v1.2.3", "1.2.3", true),
            ("1.2.3", "1.2.4", false),
            ("^1.2.3", "1.9.0", true),
            ("^1.2.3", "2.0.0", false),
            ("^1.2.3", "1.2.2", false),
            ("^0.2.3", "0.2.9", true),
            ("^0.2.3", "0.3.0", false),
            ("^0.0.3", "0.0.3", true),
            ("^0.0.3", "0.0.4", false),
            ("^0.0", "0.0.9", true),
            ("^0.0", "0.1.0", false),
            ("^0", "0.9.0", true),
            ("^0.x", "0.9.0", true),
            ("^1", "1.9.0", true),
            ("^1.2", "1.1.0", false),
            ("^1.2.3-beta.2", "1.2.3-beta.4", true),
            ("^1.2.3-beta.2", "1.2.4-beta.4", false),
            ("^1.2.3-beta.2", "1.2.3", true),
            ("~1.2.3", "1.2.9", true),
            ("~1.2.3", "1.3.0", false),
            ("~1.2", "1.2.0", true),
            ("~1", "1.9.0", true),
            ("~>1.2", "1.2.5", true),
            ("1.x", "1.9.0", true),
            ("1.x", "2.0.0", false),
            ("1.2.*", "1.2.7", true),
            ("1", "1.4.0", true),
            ("1.2", "1.3.0", false),
            (">1", "1.9.0", false),
            (">1", "2.0.0", true),
            (">1.2", "1.2.9", false),
            (">1.2", "1.3.0", true),
            (">=1.2 <2", "1.9.9", true),
            (">=1.2 <2", "2.0.0", false),
            (">= 1.2.0 < 2.0.0", "1.5.0", true),
            ("<=1.2", "1.2.9", true),
            ("<=1.2", "1.3.0", false),
            ("<1.2", "1.1.9", true),
            ("<1.2", "1.2.0", false),
            ("<2", "2.0.0-beta", false),
            ("1.0.0 - 2.0.0", "2.0.0", true),
            ("1.0.0 - 2.0.0", "2.0.1", false),
            ("1.0 - 2", "2.9.0", true),
            ("1.0 - 2", "3.0.0", false),
            ("^1.0.0 || ^2.0.0", "2.3.0", true),
            ("^1.0.0 || ^2.0.0", "3.0.0", false),
            ("1.0.0+build", "1.0.0", true),
            (">*", "1.0.0", false),
            (">=*", "1.0.0", true),
            ("latest", "1.0.0", false),
            ("next", "1.0.0", false),
            ("^1.2.3", "1.3.0-rc.1", false),
            ("1.2.3.4", "1.2.3", false),
        ] {
            assert_eq!(
                satisfies(version, range),
                expected,
                "{version} in {range:?}"
            );
        }
    }
}
