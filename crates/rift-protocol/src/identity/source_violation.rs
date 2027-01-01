//! The rules a source address follows, each as the reason of its refusal.

use std::fmt;

use rift_error::RiftError;

use super::{SourceNamespace, source_unit_address_error, source_unit_encoding_error};

/// The rule a text breaks that is no source address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SourceAddressViolation {
    /// It does not start as a source address, or names nothing after its namespace.
    Structure,
    /// The namespace is unknown.
    Namespace,
    /// A part between two `&` is no `key=value` pair.
    Pair,
    /// A value holds a character or an escape that percent-encoding does not allow.
    Encoding,
    /// The percent escapes of a value are not UTF-8.
    Utf8,
    /// A selector is repeated, or belongs to another namespace.
    Selector(SourceNamespace),
    /// A value is empty or holds a control character.
    Value,
    /// `cached` has another value than `true`.
    Cached,
    /// `registry` is no registry endpoint.
    Registry,
    /// `submodule` is no path below the root.
    Submodule,
    /// `revision` and `cached` are both there.
    States,
    /// The address names no target, several, or one its namespace does not have.
    Target(SourceNamespace),
    /// `path` is no path below the root.
    Path,
    /// `url` is not written as a parsed URL is.
    Url,
    /// A byte range follows a `key`.
    KeyRange,
    /// The byte range is malformed or reversed.
    Range,
    /// A number of the byte range starts with a needless zero.
    LeadingZero,
    /// A number of the byte range is above the largest offset.
    Offset,
}

impl fmt::Display for SourceAddressViolation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Structure => {
                "it must have a form such as rift://source?namespace=local&path=src/lib.rs"
            }
            Self::Namespace => {
                "`namespace` is not one of local, git, cargo, pypi, npm, maven, stdlib and url"
            }
            Self::Pair => "a part between two `&` is no key=value pair",
            Self::Encoding => {
                "a value holds a character that must be percent-encoded, or a wrong escape"
            }
            Self::Utf8 => "the percent escapes in a value are not UTF-8 text",
            Self::Selector(SourceNamespace::Url) => "namespace url takes only the key url",
            Self::Selector(namespace) => {
                let keys = namespace.selectors().join(", ");
                let name = namespace.as_str();
                return write!(
                    formatter,
                    "namespace {name} takes the keys {keys}, each at most once, then path or key"
                );
            }
            Self::Value => "a key has no value, or one with a control character",
            Self::Cached => {
                "`cached` takes only the value true, for the staged file; \
                 leave it out to read another state"
            }
            Self::Registry => "`registry` must be a registry endpoint, such as npmjs.org",
            Self::Submodule => {
                "`submodule` must be the path of a submodule below the root, without `.` or `..`"
            }
            Self::States => "`revision` and `cached` name two states of one file; keep one",
            Self::Target(SourceNamespace::Url) => "it must name one `url`",
            Self::Target(_) => "it must name one `path` or one `key`",
            Self::Path => {
                "`path` must be relative to the root, with `/` between names and no `.` or `..`"
            }
            Self::Url => "`url` must be an absolute URL in its normal form",
            Self::KeyRange => "a `key` names no file and takes no byte range",
            Self::Range => {
                "the byte range after `#` must be <start>-<end>, with <start> not above <end>"
            }
            Self::LeadingZero => "a number in the byte range after `#` has a leading zero",
            Self::Offset => {
                return write!(
                    formatter,
                    "a number in the byte range after `#` is above {}",
                    u64::MAX
                );
            }
        })
    }
}

impl From<SourceAddressViolation> for RiftError {
    fn from(violation: SourceAddressViolation) -> Self {
        match violation {
            SourceAddressViolation::Encoding | SourceAddressViolation::Utf8 => {
                source_unit_encoding_error()
            }
            _ => source_unit_address_error(),
        }
    }
}
