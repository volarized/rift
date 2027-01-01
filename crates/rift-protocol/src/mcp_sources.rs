//! The MCP request and result of a `sources` call: the code at one source address, or at a list.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::address_list::{self, AddressListViolation};
use crate::context::{AnswerContext, ReadContext};
use crate::error::ErrorCode;
use crate::identity::SourceAddress;

/// Most source addresses one `sources` call reads.
pub const SOURCES_MAX: usize = 100;
/// Lines per page when the call names none.
pub const SOURCES_MAX_RESULTS_DEFAULT: u64 = 1000;
/// Most lines per page a call may ask for.
pub const SOURCES_MAX_RESULTS: u64 = 10_000;

/// One source address or a list of distinct source addresses, at most [`SOURCES_MAX`]. A single
/// address and a one-element list name the same request; it serializes as the single address.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceAddresses(Vec<SourceAddress>);

impl SourceAddresses {
    /// Selects one source.
    #[must_use]
    pub fn one(address: SourceAddress) -> Self {
        Self(vec![address])
    }

    /// Selects every address of `addresses`, in order.
    ///
    /// # Errors
    /// Returns the [`AddressListViolation`] `addresses` breaks.
    pub fn new(addresses: Vec<SourceAddress>) -> Result<Self, AddressListViolation> {
        address_list::check(&addresses, SOURCES_MAX)?;
        Ok(Self(addresses))
    }

    /// Parses the text of one address.
    ///
    /// # Errors
    /// Returns [`AddressListViolation::Invalid`] for a text that is no source address.
    pub fn parse(text: &str) -> Result<Self, AddressListViolation> {
        address_list::parse_one(text).map(Self::one)
    }

    /// Parses the texts of a list, in order.
    ///
    /// # Errors
    /// Returns the [`AddressListViolation`] the list breaks, with the entry at fault.
    pub fn parse_list(texts: &[String]) -> Result<Self, AddressListViolation> {
        address_list::parse_list(texts, SOURCES_MAX).map(Self)
    }

    /// The selected addresses in request order.
    #[must_use]
    pub fn as_slice(&self) -> &[SourceAddress] {
        &self.0
    }
}

impl Serialize for SourceAddresses {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [one] => one.serialize(serializer),
            many => many.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SourceAddresses {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Shape {
            One(String),
            Many(Vec<String>),
        }
        match Shape::deserialize(deserializer)? {
            Shape::One(one) => Self::parse(&one),
            Shape::Many(many) => Self::parse_list(&many),
        }
        .map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for SourceAddresses {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SourceAddresses".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let address = generator.subschema_for::<SourceAddress>();
        schemars::json_schema!({
            "oneOf": [
                address,
                {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": SOURCES_MAX,
                    "uniqueItems": true,
                    "items": address
                }
            ]
        })
    }
}

fn default_page() -> u64 {
    crate::read::PAGE_DEFAULT
}

fn default_max_results() -> u64 {
    SOURCES_MAX_RESULTS_DEFAULT
}

/// Reads the code at one source address, or at a list, in request order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.127"))]
#[schemars(extend("examples" = [
    {"source": "rift://source?namespace=local&path=src/lib.rs"},
    {"source": ["rift://source?namespace=local&path=src/config.rs#218-361", "rift://source?namespace=local&path=src/lib.rs"], "context": "worktree=agent-a"}
]))]
pub struct SourcesParams {
    /// The worktree, commit or package release to read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("description" = crate::context::CONTEXT_DESCRIPTION))]
    pub context: Option<ReadContext>,
    /// One source address, or a list of up to 100.
    pub source: SourceAddresses,
    /// Page of each source. Starts at 1.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// Lines per page.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = SOURCES_MAX_RESULTS))]
    pub max_results: u64,
}

/// One requested address: the page of its lines, or why it could not be read.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(untagged)]
pub enum SourceEntry {
    /// The page of its lines.
    Lines(SourceLines),
    /// Why it could not be read.
    Failed(SourceFailure),
}

impl SourceEntry {
    /// The address of the entry.
    #[must_use]
    pub const fn source(&self) -> &SourceAddress {
        match self {
            Self::Lines(lines) => &lines.source,
            Self::Failed(failure) => &failure.source,
        }
    }

    /// Replaces the address of the entry.
    pub fn set_source(&mut self, source: SourceAddress) {
        match self {
            Self::Lines(lines) => lines.source = source,
            Self::Failed(failure) => failure.source = source,
        }
    }

    /// The context of this entry alone, when the entries of the answer read different ones.
    #[must_use]
    pub const fn context(&self) -> Option<&AnswerContext> {
        match self {
            Self::Lines(lines) => lines.context.as_ref(),
            Self::Failed(failure) => failure.context.as_ref(),
        }
    }

    /// Names the context of this entry alone.
    pub fn set_context(&mut self, context: Option<AnswerContext>) {
        match self {
            Self::Lines(lines) => lines.context = context,
            Self::Failed(failure) => failure.context = context,
        }
    }
}

/// One address of a list that could not be read. The other addresses are answered.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceFailure {
    /// The requested address.
    pub source: SourceAddress,
    /// What this entry read, when the sources of the answer belong to several projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<AnswerContext>,
    /// Why the address could not be read.
    pub code: ErrorCode,
    /// The reason, and what to do next.
    pub message: String,
}

/// One requested source and the page of its lines. A page past the last has no lines.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceLines {
    /// The address read.
    pub source: SourceAddress,
    /// What this entry read, when the sources of the answer belong to several projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<AnswerContext>,
    /// The file path, key or URL of the source.
    pub path: String,
    /// One-based line where this page starts in the file. Absent past the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_u64))]
    pub first_line: Option<u64>,
    /// One-based line where this page ends in the file. Absent past the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_u64))]
    pub last_line: Option<u64>,
    /// The lines of this page, with their own line breaks and none after the last line.
    pub text: String,
    /// The page. Starts at 1.
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// The number of pages of this source.
    #[schemars(range(min = 1_u64))]
    pub pages: u64,
}

/// The code of each requested source, in request order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [
    {"sources":[{"source":"rift://source?namespace=local&path=src/lib.rs","path":"src/lib.rs","first_line":1,"last_line":2,"text":"pub mod config;\npub mod error;","page":1,"pages":1}]},
    {"sources":[{"source":"rift://source?namespace=local&path=src/lib.rs","path":"src/lib.rs","first_line":1,"last_line":2,"text":"pub mod config;\npub mod error;","page":1,"pages":1},{"source":"rift://source?namespace=local&path=src/gone.rs","code":"resource_not_found","message":"requested source path does not exist: rift://source?namespace=local&path=src/gone.rs; search or list first, then retry with a path that answer returned"}]}
]))]
pub struct SourcesToolResult {
    /// What the answer read, as its context line names it. Absent when the sources belong to
    /// several projects: then each entry names its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<AnswerContext>,
    /// One entry for each requested address.
    #[schemars(length(min = 1, max = SOURCES_MAX))]
    pub sources: Vec<SourceEntry>,
}

impl SourceLines {
    /// The page `page` of `text`, which starts at line `first_line` of its file, at
    /// `max_results` lines per page. A page after the last one has no lines.
    #[must_use]
    pub fn page_of(
        source: SourceAddress,
        path: String,
        text: &str,
        first_line: u64,
        page: u64,
        max_results: u64,
    ) -> Self {
        let lines = text.split_inclusive('\n').collect::<Vec<_>>();
        let count = lines.len() as u64;
        let pages = count.div_ceil(max_results).max(1);
        let index = |line: u64| usize::try_from(line).unwrap_or(usize::MAX).min(lines.len());
        let from = index(page.saturating_sub(1).saturating_mul(max_results));
        let to = index(page.saturating_mul(max_results));
        let shown = &lines[from..to];
        let joined = shown.concat();
        let body = joined
            .strip_suffix("\r\n")
            .or_else(|| joined.strip_suffix('\n'))
            .unwrap_or(&joined)
            .to_owned();
        let first = first_line + from as u64;
        let last = first + (shown.len() as u64).saturating_sub(1);
        let exists = page <= pages;
        Self {
            source,
            context: None,
            path,
            first_line: exists.then_some(first),
            last_line: exists.then_some(last),
            text: body,
            page,
            pages,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(path: &str) -> SourceAddress {
        SourceAddress::parse(&format!("rift://source?namespace=local&path={path}"))
            .expect("address")
    }

    #[test]
    fn one_address_and_a_list_of_one_name_the_same_request() {
        let one: SourceAddresses =
            serde_json::from_str("\"rift://source?namespace=local&path=a\"").expect("one");
        let many: SourceAddresses =
            serde_json::from_str("[\"rift://source?namespace=local&path=a\"]").expect("many");
        assert_eq!(one, many);
        assert_eq!(
            serde_json::to_string(&one).expect("serialize"),
            "\"rift://source?namespace=local&path=a\""
        );
    }

    #[test]
    fn a_list_must_be_distinct_and_bounded() {
        assert_eq!(
            SourceAddresses::new(Vec::new()),
            Err(AddressListViolation::Empty)
        );
        assert_eq!(
            SourceAddresses::new(vec![address("b"), address("a"), address("a")]),
            Err(AddressListViolation::Repeated {
                address: "rift://source?namespace=local&path=a".to_owned(),
                first: 2,
                again: 3,
            })
        );
        let many = (0..=SOURCES_MAX)
            .map(|n| address(&format!("f{n}")))
            .collect();
        assert_eq!(
            SourceAddresses::new(many),
            Err(AddressListViolation::TooMany { max: SOURCES_MAX })
        );
    }

    #[test]
    fn a_wrong_address_is_named_with_its_entry_and_the_right_form() {
        let refused = |value: serde_json::Value| {
            serde_json::from_value::<SourceAddresses>(value)
                .expect_err("the argument is refused")
                .to_string()
        };
        assert_eq!(
            refused(serde_json::json!([
                "rift://source?namespace=local&path=a",
                "src/lib.rs"
            ])),
            "entry 2, `src/lib.rs`, is no source address: it must have a form such as \
             rift://source?namespace=local&path=src/lib.rs"
        );
        assert_eq!(
            refused(serde_json::json!(
                "rift://source?namespace=local&path=app/base.py&worktree=w1"
            )),
            "`rift://source?namespace=local&path=app/base.py&worktree=w1` must be written \
             rift://source?namespace=local&worktree=w1&path=app/base.py"
        );
        let long = refused(serde_json::json!("x".repeat(100_000)));
        assert!(long.len() < 400, "{}", long.len());
    }

    #[test]
    fn a_page_holds_its_lines_without_the_last_line_break() {
        let page =
            |page, max| SourceLines::page_of(address("a"), "a".into(), "x\ny\r\nz\n", 5, page, max);
        let first = page(1, 2);
        assert_eq!((first.first_line, first.last_line), (Some(5), Some(6)));
        assert_eq!(first.text, "x\ny");
        assert_eq!(first.pages, 2);
        let second = page(2, 2);
        assert_eq!((second.first_line, second.last_line), (Some(7), Some(7)));
        assert_eq!(second.text, "z");
        let past = page(3, 2);
        assert_eq!((past.first_line, past.last_line), (None, None));
        assert_eq!((past.text.as_str(), past.page, past.pages), ("", 3, 2));
    }

    #[test]
    fn an_entry_is_told_apart_by_its_fields() {
        let lines = SourceLines::page_of(address("a"), "a".into(), "x\n", 1, 1, 10);
        let answer = SourcesToolResult {
            context: None,
            sources: vec![
                SourceEntry::Lines(lines),
                SourceEntry::Failed(SourceFailure {
                    source: address("b"),
                    context: None,
                    code: ErrorCode::ResourceNotFound,
                    message: "no such file".to_owned(),
                }),
            ],
        };
        let value = serde_json::to_value(&answer).expect("serialize");
        assert_eq!(
            value["sources"][1],
            serde_json::json!({
                "source": "rift://source?namespace=local&path=b",
                "code": "resource_not_found",
                "message": "no such file",
            })
        );
        let read: SourcesToolResult = serde_json::from_value(value).expect("deserialize");
        assert_eq!(read, answer);
    }

    #[test]
    fn an_empty_text_is_one_empty_page() {
        let page = SourceLines::page_of(address("a"), "a".into(), "", 1, 1, 10);
        assert_eq!((page.first_line, page.last_line), (Some(1), Some(1)));
        assert_eq!(page.pages, 1);
        assert_eq!(page.text, "");
    }
}
