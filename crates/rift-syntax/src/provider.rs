//! The contract every language syntax provider serves.

use rift_core::{FileKey, ProjectPath};
use rift_error::RiftError;
use rift_error::errors;
use rift_protocol::configuration::{
    SYNTAX_DEPTH_DEFAULT, SYNTAX_ELEMENTS_DEFAULT, SYNTAX_FILE_BYTES_DEFAULT, SyntaxConfiguration,
};
use rift_protocol::read::{Language, SyntaxKind};
use serde::Serialize;

use crate::document::SyntaxDocument;

/// Syntax bound named in configuration or evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyntaxBound {
    /// Accepted source bytes.
    SourceBytesMax,
    /// Accepted syntax elements.
    SyntaxElementsMax,
    /// Accepted syntax depth.
    SyntaxDepthMax,
    /// Accepted query captures.
    CapturesMax,
}

/// Bytes accepted in one part under the default `[providers.syntax]` table.
pub(crate) const SOURCE_BYTES_MAX_DEFAULT: usize = bound(SYNTAX_FILE_BYTES_DEFAULT);
/// Syntax elements accepted in one part under the default `[providers.syntax]` table.
pub(crate) const SYNTAX_ELEMENTS_MAX_DEFAULT: usize = bound(SYNTAX_ELEMENTS_DEFAULT);
/// Syntax depth accepted in one part under the default `[providers.syntax]` table.
pub(crate) const SYNTAX_DEPTH_MAX_DEFAULT: usize = bound(SYNTAX_DEPTH_DEFAULT);

/// One configured bound as an in-memory count. A bound past the address space
/// saturates: no source larger than memory can be parsed anyway, and
/// configuration acceptance keeps every key far below it.
const fn bound(value: u64) -> usize {
    if value > usize::MAX as u64 {
        usize::MAX
    } else {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "the branch above proves the value fits in usize"
        )]
        let fitted = value as usize;
        fitted
    }
}

/// Source accepted to sans-I/O syntax analysis.
#[derive(Debug, Clone, Copy)]
pub struct SyntaxSource<'a> {
    /// Canonical project-relative path.
    pub path: &'a ProjectPath,
    /// UTF-8 source text.
    pub text: &'a str,
    /// Identity key of `text` the caller already holds: a Git blob or stat key for a file, the
    /// key of the unit a package source came from. Facts record it, and every later check that
    /// facts belong to a source compares keys; the provider never derives it from `text`.
    /// `None` names text no file holds, such as a macro expansion: no check accepts such facts.
    pub identity: Option<&'a FileKey>,
}

/// Bounded syntax acceptance limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[allow(clippy::struct_field_names)]
pub struct SyntaxLimits {
    source_bytes_max: usize,
    syntax_elements_max: usize,
    syntax_depth_max: usize,
    by_part: bool,
}

impl SyntaxLimits {
    /// Constructs positive syntax bounds.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] naming the first zero bound.
    pub fn new(
        source_bytes_max: usize,
        syntax_elements_max: usize,
        syntax_depth_max: usize,
    ) -> Result<Self, RiftError> {
        let bounds = [
            (source_bytes_max, SyntaxBound::SourceBytesMax),
            (syntax_elements_max, SyntaxBound::SyntaxElementsMax),
            (syntax_depth_max, SyntaxBound::SyntaxDepthMax),
        ];
        for (value, bound) in bounds {
            if value == 0 {
                let bound = match bound {
                    SyntaxBound::SourceBytesMax => "source_bytes_max",
                    SyntaxBound::SyntaxElementsMax => "syntax_elements_max",
                    SyntaxBound::SyntaxDepthMax => "syntax_depth_max",
                    SyntaxBound::CapturesMax => "captures_max",
                };
                return errors::syntax::zero_limit().bound(bound).fail();
            }
        }
        Ok(Self {
            source_bytes_max,
            syntax_elements_max,
            syntax_depth_max,
            by_part: false,
        })
    }

    /// The bounds every provider parses under unless the caller supplies others.
    pub const DEFAULT: Self = Self::declared(
        SOURCE_BYTES_MAX_DEFAULT,
        SYNTAX_ELEMENTS_MAX_DEFAULT,
        SYNTAX_DEPTH_MAX_DEFAULT,
    );

    /// The bounds one `[providers.syntax]` table states.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] naming the first zero bound; configuration
    /// acceptance refuses such a table before it reaches this call.
    pub fn from_configuration(configuration: &SyntaxConfiguration) -> Result<Self, RiftError> {
        Self::new(
            bound(configuration.max_file.bytes()),
            bound(configuration.max_syntax_elements),
            bound(configuration.max_depth),
        )
    }

    /// Constructs bounds from compile-time constants.
    ///
    /// # Panics
    ///
    /// Panics when a bound is zero. [`Self::DEFAULT`] evaluates it in a
    /// `const` item, so a zero default fails the build, not a request.
    pub(crate) const fn declared(
        source_bytes_max: usize,
        syntax_elements_max: usize,
        syntax_depth_max: usize,
    ) -> Self {
        assert!(
            source_bytes_max > 0,
            "a provider's declared source byte bound must be positive"
        );
        assert!(
            syntax_elements_max > 0,
            "a provider's declared syntax element bound must be positive"
        );
        assert!(
            syntax_depth_max > 0,
            "a provider's declared syntax depth bound must be positive"
        );
        Self {
            source_bytes_max,
            syntax_elements_max,
            syntax_depth_max,
            by_part: false,
        }
    }

    /// Returns maximum accepted source bytes.
    #[must_use]
    pub const fn source_bytes_max(self) -> usize {
        self.source_bytes_max
    }

    /// Returns maximum accepted syntax elements.
    #[must_use]
    pub const fn syntax_elements_max(self) -> usize {
        self.syntax_elements_max
    }

    /// Returns maximum accepted syntax depth.
    #[must_use]
    pub const fn syntax_depth_max(self) -> usize {
        self.syntax_depth_max
    }

    /// Applies the bounds to successive parts of an indexed file. A standalone
    /// request for one bounded unit still has to fit in that unit.
    #[must_use]
    pub const fn for_index(self) -> Self {
        Self {
            by_part: true,
            ..self
        }
    }

    pub(crate) const fn by_part(self) -> bool {
        self.by_part
    }

    pub(crate) const fn accepts_bytes(self, bytes: usize) -> bool {
        bytes <= u32::MAX as usize && (self.by_part || bytes <= self.source_bytes_max)
    }

    pub(crate) const fn accepts_rows(self, rows: usize) -> bool {
        self.by_part || rows <= self.syntax_elements_max
    }

    pub(crate) const fn accepts_depth(self, depth: usize) -> bool {
        self.by_part || depth <= self.syntax_depth_max
    }

    /// A parent chain on a joined tree cannot visit more nodes than the tree holds.
    pub(crate) fn ancestor_steps(self, root: tree_sitter::Node<'_>) -> usize {
        if self.by_part {
            root.descendant_count()
        } else {
            self.syntax_depth_max
        }
    }

    /// Charge work across part boundaries. A standalone unit has only one allowance.
    pub(crate) fn advance(self, used: usize, amount: usize, maximum: usize) -> Option<usize> {
        let next = used.checked_add(amount)?;
        if self.by_part {
            Some(next % maximum)
        } else {
            (next <= maximum).then_some(next)
        }
    }

    /// Checks the input before handing byte offsets to Tree-sitter.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] naming the source's size and the bound when it is larger.
    pub(crate) fn admit_source(self, source: SyntaxSource<'_>) -> Result<(), RiftError> {
        if !self.accepts_bytes(source.text.len()) {
            return errors::syntax::source_too_large()
                .path(source.path)
                .source_bytes(source.text.len())
                .source_bytes_max(if self.by_part {
                    u32::MAX as usize
                } else {
                    self.source_bytes_max
                })
                .fail();
        }
        Ok(())
    }
}

/// Work on rows that a single visit can expand into (for instance the leaves
/// of a Rust use group). Charge copies of path components as well as visits.
pub(crate) struct RowBudget {
    limits: SyntaxLimits,
    part: rift_core::LoopBudget,
    completed: usize,
    repeated: crate::extract::RepeatedNames,
}

impl RowBudget {
    pub(crate) fn new(limits: SyntaxLimits) -> Self {
        Self {
            limits,
            part: rift_core::LoopBudget::new(limits.syntax_elements_max()),
            completed: 0,
            repeated: crate::extract::RepeatedNames::within(limits),
        }
    }

    pub(crate) fn consume(&mut self) -> Result<(), RiftError> {
        if self.part.remaining() == 0 && self.limits.by_part() {
            let count = self.part.consumed();
            self.repeated
                .count(std::mem::size_of::<crate::ByteRange>(), count)?;
            self.completed += count;
            self.part = rift_core::LoopBudget::new(count);
        }
        self.part
            .consume()
            .map_err(|_| errors::syntax::facts_count_exceeded().error())
    }

    pub(crate) const fn limits(&self) -> SyntaxLimits {
        self.limits
    }

    pub(crate) fn consumed(&self) -> usize {
        self.completed + self.part.consumed()
    }
}

impl Default for SyntaxLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// One language's bounded syntax fact provider.
///
/// Object safe: the registry serves shipped providers as trait objects,
/// selected by file extension or language identity.
pub trait SyntaxProvider: std::fmt::Debug + Send + Sync {
    /// The language identity this provider files facts under.
    fn language(&self) -> &Language;

    /// Parses source under `limits` and extracts named syntax elements and declarations.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for incompatible grammar, cancellation, or an
    /// exceeded bound.
    fn analyze(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
    ) -> Result<SyntaxDocument, RiftError>;

    /// Answers what [`analyze`](Self::analyze) answers for `source` and parses only what
    /// changed since the tree `held` keeps, a tree of any earlier text of the same file.
    /// `held` keeps the new tree when it has no syntax error. A provider that reuses no tree
    /// leaves `held` as it is.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`analyze`](Self::analyze).
    fn analyze_held(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
        _held: &mut crate::HeldTree,
    ) -> Result<SyntaxDocument, RiftError> {
        self.analyze(source, limits)
    }

    /// Returns declaration ranges containing parser errors or occurring within parser error subtrees.
    ///
    /// # Errors
    /// Returns the existing syntax refusal for an unknown grammar or an exceeded bound.
    fn invalid_declarations(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
        declarations: &[crate::ByteRange],
    ) -> Result<std::collections::BTreeSet<crate::ByteRange>, RiftError> {
        crate::parse_errors::invalid_declarations(self.language(), source, limits, declarations)
    }

    /// Portable structural kinds for one grammar syntax element kind.
    fn syntax_element_kinds(&self, kind: &str) -> Vec<SyntaxKind>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_limits_reject_each_zero_bound_with_its_configuration_name() {
        let cases = [
            (SyntaxLimits::new(0, 1, 1), "source_bytes_max"),
            (SyntaxLimits::new(1, 0, 1), "syntax_elements_max"),
            (SyntaxLimits::new(1, 1, 0), "syntax_depth_max"),
        ];
        for (result, bound_name) in cases {
            let error = result.expect_err("zero bound");
            assert_eq!(error.slug(), rift_error::errors::syntax::zero_limit::SLUG);
            assert_eq!(
                error.context().collect::<Vec<_>>(),
                vec![("bound", bound_name.to_owned())]
            );
        }
    }

    #[test]
    fn test_limits_accept_positive_bounds_from_both_constructors() {
        let accepted = SyntaxLimits::new(3, 4, 5).expect("positive bounds");
        assert_eq!(accepted, SyntaxLimits::declared(3, 4, 5));
        assert_eq!(accepted.source_bytes_max(), 3);
        assert_eq!(accepted.syntax_elements_max(), 4);
        assert_eq!(accepted.syntax_depth_max(), 5);
    }

    #[test]
    fn indexed_parts_use_the_configured_sizes() {
        let limits = SyntaxLimits::from_configuration(&SyntaxConfiguration {
            max_file: rift_protocol::configuration::ByteSize::from_bytes(7),
            max_syntax_elements: 3,
            max_depth: 2,
            ..SyntaxConfiguration::default()
        })
        .expect("bounds")
        .for_index();
        assert_eq!(limits.source_bytes_max(), 7);
        assert_eq!(limits.syntax_elements_max(), 3);
        assert_eq!(limits.syntax_depth_max(), 2);
        let text = "123456éabcdefghi";
        let first = crate::held_tree::input(text, 0, limits);
        assert_eq!(first, b"123456");
        assert_eq!(
            crate::held_tree::input(text, first.len(), limits),
            "éabcde".as_bytes()
        );
        assert!(crate::held_tree::input(text, text.len(), limits).is_empty());
    }

    #[test]
    fn test_from_configuration_reads_every_key_and_defaults_match_the_table() {
        use rift_protocol::configuration::ByteSize;

        assert_eq!(
            SyntaxLimits::from_configuration(&SyntaxConfiguration::default())
                .expect("default configuration is valid"),
            SyntaxLimits::DEFAULT
        );
        let configured = SyntaxLimits::from_configuration(&SyntaxConfiguration {
            max_file: ByteSize::from_bytes(16 << 20),
            max_syntax_elements: 5_000_000,
            max_depth: 2_048,
            ..SyntaxConfiguration::default()
        })
        .expect("positive bounds");
        assert_eq!(
            configured,
            SyntaxLimits::new(16 << 20, 5_000_000, 2_048).expect("bounds")
        );
        let zero = SyntaxConfiguration {
            max_syntax_elements: 0,
            ..SyntaxConfiguration::default()
        };
        assert!(SyntaxLimits::from_configuration(&zero).is_err());
    }
}
