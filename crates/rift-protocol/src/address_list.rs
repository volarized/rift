//! The rules one address argument follows: a single address, or a list of distinct addresses.

use std::collections::BTreeMap;
use std::fmt;

use rift_error::{RiftError, shown::excerpt};

use crate::identity::{SourceAddress, SymbolAddress};

/// Why an address argument is refused. Entries count from 1.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AddressListViolation {
    /// The list holds no address.
    Empty,
    /// The list holds more addresses than one call takes.
    TooMany {
        /// Most addresses of one list.
        max: usize,
    },
    /// The list names one address twice.
    Repeated {
        /// The [`excerpt`] of the address both entries name.
        address: String,
        /// The entry that names it first.
        first: usize,
        /// The entry that names it again.
        again: usize,
    },
    /// The text of an entry, or of the single address, is no address of the expected kind.
    Invalid {
        /// The entry; `None` for a single address.
        entry: Option<usize>,
        /// The [`excerpt`] of the text.
        text: String,
        /// What the text has to be instead.
        expected: String,
    },
}

impl fmt::Display for AddressListViolation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("the list is empty; name at least one address"),
            Self::TooMany { max } => {
                write!(formatter, "the list holds more than {max} addresses")
            }
            Self::Repeated {
                address,
                first,
                again,
            } => write!(
                formatter,
                "entry {again} repeats entry {first}, {address}; name each address once"
            ),
            Self::Invalid {
                entry,
                text,
                expected,
            } => {
                if let Some(entry) = entry {
                    return write!(formatter, "entry {entry}, `{text}`, {expected}");
                }
                write!(formatter, "`{text}` {expected}")
            }
        }
    }
}

impl std::error::Error for AddressListViolation {}

/// A kind of address an argument takes, one or a list.
pub(crate) trait ListedAddress: Ord + Sized {
    /// Parses the canonical spelling.
    fn canonical(text: &str) -> Result<Self, RiftError>;

    /// The address `text` names, whatever the order of its keys and the escapes in it, or what
    /// keeps it from being one, as the rest of a sentence that starts with the text.
    fn respelled(text: &str) -> Result<Self, String>;

    /// The canonical spelling.
    fn spelling(&self) -> &str;
}

impl ListedAddress for SymbolAddress {
    fn canonical(text: &str) -> Result<Self, RiftError> {
        Self::parse(text)
    }

    fn respelled(text: &str) -> Result<Self, String> {
        Self::parse_lenient(text).map_err(|_| {
            "is no symbol address of the form rift://symbol/<language>[/<module>][#<member>]"
                .to_owned()
        })
    }

    fn spelling(&self) -> &str {
        self.as_str()
    }
}

impl ListedAddress for SourceAddress {
    fn canonical(text: &str) -> Result<Self, RiftError> {
        Self::parse(text)
    }

    fn respelled(text: &str) -> Result<Self, String> {
        Self::parse_lenient(text).map_err(|rule| format!("is no source address: {rule}"))
    }

    fn spelling(&self) -> &str {
        self.as_str()
    }
}

/// Parses the text of a single address.
///
/// # Errors
/// Returns [`AddressListViolation::Invalid`] with the rule the text breaks, or with the
/// canonical spelling when only the spelling is wrong.
pub(crate) fn parse_one<A: ListedAddress>(text: &str) -> Result<A, AddressListViolation> {
    A::canonical(text).map_err(|_| invalid::<A>(None, text))
}

/// Parses the texts of a list of at most `max` distinct addresses, in order.
///
/// # Errors
/// Returns the first [`AddressListViolation`] the list breaks.
pub(crate) fn parse_list<A: ListedAddress>(
    texts: &[String],
    max: usize,
) -> Result<Vec<A>, AddressListViolation> {
    if texts.len() > max {
        return Err(AddressListViolation::TooMany { max });
    }
    let addresses = texts
        .iter()
        .enumerate()
        .map(|(index, text)| A::canonical(text).map_err(|_| invalid::<A>(Some(index + 1), text)))
        .collect::<Result<Vec<_>, _>>()?;
    check(&addresses, max)?;
    Ok(addresses)
}

/// Accepts a list of 1 to `max` distinct addresses.
///
/// # Errors
/// Returns the first [`AddressListViolation`] the list breaks.
pub(crate) fn check<A: ListedAddress>(
    addresses: &[A],
    max: usize,
) -> Result<(), AddressListViolation> {
    if addresses.is_empty() {
        return Err(AddressListViolation::Empty);
    }
    if addresses.len() > max {
        return Err(AddressListViolation::TooMany { max });
    }
    let mut entries = BTreeMap::new();
    for (index, address) in addresses.iter().enumerate() {
        if let Some(first) = entries.insert(address, index + 1) {
            return Err(AddressListViolation::Repeated {
                address: excerpt(address.spelling()),
                first,
                again: index + 1,
            });
        }
    }
    Ok(())
}

fn invalid<A: ListedAddress>(entry: Option<usize>, text: &str) -> AddressListViolation {
    let expected = match A::respelled(text) {
        Ok(address) => {
            let spelling = excerpt(address.spelling());
            if spelling == address.spelling() {
                format!("must be written {spelling}")
            } else {
                "must have its keys in the order, and its escapes in the form, that Rift prints"
                    .to_owned()
            }
        }
        Err(expected) => expected,
    };
    AddressListViolation::Invalid {
        entry,
        text: excerpt(text),
        expected,
    }
}

#[cfg(test)]
mod tests {
    use super::{AddressListViolation, parse_list, parse_one};
    use crate::identity::{SourceAddress, SymbolAddress};

    fn refused(text: &str) -> String {
        parse_one::<SourceAddress>(text)
            .expect_err("the address is refused")
            .to_string()
    }

    #[test]
    fn a_source_address_is_refused_with_the_rule_it_breaks() {
        for (selectors, rule) in [
            (
                "project&path=a",
                "`namespace` is not one of local, git, cargo,",
            ),
            (
                "local&cached=false&path=a",
                "`cached` takes only the value true, for the staged file; \
                 leave it out to read another state",
            ),
            (
                "local&revision=HEAD&cached=false&path=a",
                "`cached` takes only the value true, for the staged file; \
                 leave it out to read another state",
            ),
            (
                "local&branch=main&path=a",
                "namespace local takes the keys project, module,",
            ),
            ("local&revision=x&revision=x&path=a", "each at most once"),
            (
                "local&revision=x&cached=true&path=a",
                "`revision` and `cached` name two states",
            ),
            ("local&profile=&path=a", "a key has no value"),
            ("local&submodule=../b&path=a", "`submodule` must be"),
            ("cargo&registry=&path=a", "a key has no value"),
            ("local&worktree=w1", "it must name one `path` or one `key`"),
            (
                "local&path=a&path=b",
                "it must name one `path` or one `key`",
            ),
            ("url&path=a", "it must name one `url`"),
            ("url&url=relative", "`url` must be"),
            ("local&path=../a", "`path` must be"),
            ("local&path=a&", "is no key=value pair"),
            (
                "local&path=%G0",
                "a character that must be percent-encoded, or a wrong escape",
            ),
            (
                "local&path=%C3%28",
                "the percent escapes in a value are not UTF-8 text",
            ),
            ("local&path=a#2-1", "the byte range after `#` must be"),
            ("local&path=a#1", "the byte range after `#` must be"),
            ("local&path=a#1-", "the byte range after `#` must be"),
            (
                "local&path=a#01-2",
                "in the byte range after `#` has a leading zero",
            ),
            (
                "local&path=a#0-18446744073709551616",
                "in the byte range after `#` is above 18446744073709551615",
            ),
            ("local&key=a#0-1", "a `key` names no file"),
        ] {
            let text = format!("rift://source?namespace={selectors}");
            let message = refused(&text);
            assert!(
                message.starts_with(&format!("`{text}` is no source address: ")),
                "{message}"
            );
            assert!(message.contains(rule), "{message}");
        }
    }

    #[test]
    fn a_refusal_shows_a_bounded_part_of_a_long_address() {
        let long = "a".repeat(100_000);
        let source = format!("rift://source?namespace=local&path={long}");
        let symbol = format!("rift://symbol/rust/app#{long}");
        let misplaced = format!("{source}&worktree=w1");
        let repeated = |violation: Result<(), AddressListViolation>| {
            let message = violation.expect_err("the list is refused").to_string();
            assert!(
                message.starts_with("entry 2 repeats entry 1, rift://"),
                "{message}"
            );
            assert!(
                message.ends_with("...; name each address once"),
                "{message}"
            );
            assert!(message.len() < 400, "{}", message.len());
        };
        repeated(parse_list::<SourceAddress>(&[source.clone(), source], 100).map(|_| ()));
        repeated(parse_list::<SymbolAddress>(&[symbol.clone(), symbol], 100).map(|_| ()));
        let message = refused(&misplaced);
        assert!(
            message.contains("must have its keys in the order"),
            "{message}"
        );
        assert!(message.len() < 400, "{}", message.len());
    }
}
