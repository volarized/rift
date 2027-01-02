//! TypeScript `VersionRange` uses npm comparators with prereleases included.

use super::{ALTERNATIVE, Bounds, HYPHEN, Partial, Sign, Version, next_version};

pub(super) fn satisfies(version: &str, range: &str) -> bool {
    let Ok(mut version) = Version::parse(version) else {
        return false;
    };
    version.build = semver::BuildMetadata::EMPTY;
    let mut matched = false;
    let mut alternatives = false;
    for alternative in range
        .trim()
        .split(ALTERNATIVE)
        .filter(|part| !part.is_empty())
    {
        alternatives = true;
        let Some(bounds) = read(alternative) else {
            return false;
        };
        matched |= bounds.above.iter().all(|bound| version > *bound)
            && bounds.least.iter().all(|bound| version >= *bound)
            && bounds.most.iter().all(|bound| version <= *bound)
            && bounds.below.iter().all(|bound| version < *bound);
    }
    !alternatives || matched
}

fn partial(text: &str) -> Option<Partial> {
    let (version, build) = text
        .split_once('+')
        .map_or((text, None), |(a, b)| (a, Some(b)));
    if build.is_some_and(|build| build.is_empty() || !build.bytes().all(identifier)) {
        return None;
    }
    let (numbers, pre) = version
        .split_once('-')
        .map_or((version, None), |(a, b)| (a, Some(b)));
    let parts = numbers.split('.').collect::<Vec<_>>();
    if parts.len() > 3
        || (build.is_some() && parts.len() != 3)
        || pre.is_some_and(|pre| parts.len() != 3 || pre.is_empty() || !pre.bytes().all(identifier))
    {
        return None;
    }
    for part in parts {
        if matches!(part, "*" | "x" | "X" | "0") {
            continue;
        }
        if part.is_empty()
            || part.starts_with('0')
            || !part.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
    }
    Partial::parse(text)
}

fn identifier(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.')
}

fn read(text: &str) -> Option<Bounds> {
    let words = text.split_whitespace().collect::<Vec<_>>();
    if words.is_empty() {
        return None;
    }
    let mut bounds = Bounds::default();
    if let [from, HYPHEN, to] = words[..] {
        let (from, to) = (partial(from)?, partial(to)?);
        if from.major.is_some() {
            bounds.least.push(from.least());
        }
        if to.major.is_some() {
            if to.patch.is_some() {
                bounds.most.push(to.least());
            } else {
                bounds.below.push(stable(to.past()?));
            }
        }
        return Some(bounds);
    }
    for word in words {
        if word.starts_with("~>") {
            return None;
        }
        let (sign, text) = Sign::split(word);
        add(&mut bounds, sign, &partial(text)?)?;
    }
    Some(bounds)
}

fn stable(mut version: Version) -> Version {
    version.pre = semver::Prerelease::EMPTY;
    version
}

fn add(bounds: &mut Bounds, sign: Sign, version: &Partial) -> Option<()> {
    if version.major.is_none() {
        if matches!(sign, Sign::Below | Sign::Above) {
            bounds.below.push(Version::new(0, 0, 0));
        }
        return Some(());
    }
    let whole = version.patch.is_some();
    let mut least = version.least();
    match sign {
        Sign::AtLeast | Sign::Below if !whole => {
            least = next_version(least.major, least.minor, least.patch)?;
            if sign == Sign::AtLeast {
                bounds.least.push(least);
            } else {
                bounds.below.push(least);
            }
        }
        Sign::Above | Sign::AtMost if !whole => {
            let next = version.past()?;
            if sign == Sign::Above {
                bounds.least.push(next);
            } else {
                bounds.below.push(next);
            }
        }
        Sign::Equal if !whole => {
            bounds
                .least
                .push(next_version(least.major, least.minor, least.patch)?);
            bounds.below.push(version.past()?);
        }
        Sign::Caret | Sign::Tilde => {
            bounds.least.push(least);
            let past = if sign == Sign::Caret {
                version.past_caret()?
            } else {
                version.past_tilde()?
            };
            bounds.below.push(stable(past));
        }
        _ => {
            bounds.add(sign, version)?;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::satisfies;

    #[test]
    fn compiler_ranges_include_prereleases_and_keep_the_compiler_grammar() {
        for (range, version, expected) in [
            ("*", "6.0.0-dev.1", true),
            ("5", "5.9.0-beta", true),
            ("5 ||", "6.0.0-dev.1", false),
            ("||", "6.0.0-dev.1", true),
            (">= 5", "5.8.2", false),
            ("~>5.0", "5.8.2", false),
            ("v5.0", "5.8.2", false),
            ("5+foo", "5.8.2", false),
            ("<=*", "6.0.0-dev.1", true),
            (">*", "6.0.0-dev.1", false),
            ("5.8.2", "5.8.2", true),
            ("5.8.2", "5.8.3", false),
            ("~5.8", "5.9.0-beta", true),
            ("^5.8", "6.0.0-dev.1", true),
            ("5.8.2 - 5.9", "5.9.0-beta", true),
            ("<6", "6.0.0-dev.1", false),
        ] {
            assert_eq!(satisfies(version, range), expected, "{version} in {range}");
        }
    }
}
