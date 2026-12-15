//! Converts a negotiated Rust semantic-token answer into physical declaration ranges.

use lsp_types::{
    SemanticToken, SemanticTokenModifier, SemanticTokenType, SemanticTokensClientCapabilities,
    SemanticTokensClientCapabilitiesRequests, SemanticTokensFullOptions, SemanticTokensLegend,
    TokenFormat,
};
use rift_core::{ProjectPath, SourceRange};

use crate::capabilities::PositionEncoding;
use crate::position::LineIndex;

const MACRO: SemanticTokenModifier = SemanticTokenModifier::new("macro");
const ATTRIBUTE: SemanticTokenModifier = SemanticTokenModifier::new("attribute");
const CONSTANT: SemanticTokenModifier = SemanticTokenModifier::new("constant");
const ASSOCIATED: SemanticTokenModifier = SemanticTokenModifier::new("associated");
const TRAIT: SemanticTokenModifier = SemanticTokenModifier::new("trait");
const RUST_CONST: SemanticTokenType = SemanticTokenType::new("const");
const RUST_STATIC: SemanticTokenType = SemanticTokenType::new("static");

/// Which source-local declaration kind Rust reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RustDeclarationKind {
    /// A local variable declared by an authored pattern.
    Local,
    /// A formal parameter.
    Parameter,
}

/// One authored source-local declaration token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RustDeclarationToken {
    /// Physical UTF-8 byte range.
    pub range: SourceRange,
    /// Kind granted by the engine.
    pub kind: RustDeclarationKind,
}

/// Which declaration a macro-tagged token names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RustMacroDeclarationKind {
    /// A function name.
    Function,
    /// A formal parameter.
    Parameter,
    /// A static item name.
    Static,
}

/// One macro-tagged declaration token, retained separately from ordinary Rust bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RustMacroDeclarationToken {
    /// Physical UTF-8 byte range in the opened Rust unit.
    pub range: SourceRange,
    /// Declaration kind the server identified.
    pub kind: RustMacroDeclarationKind,
}

/// One macro-tagged constant declaration in the original Rust unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RustMacroConstantToken {
    /// Physical UTF-8 byte range in the opened Rust unit.
    pub range: SourceRange,
    /// Whether the engine placed the constant under an associated owner.
    pub associated: bool,
}

/// Declaration observations for the exact source opened in one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustDeclarationTokens {
    path: ProjectPath,
    version: i32,
    tokens: Vec<RustDeclarationToken>,
    macro_tokens: Vec<RustMacroDeclarationToken>,
    macro_constants: Vec<RustMacroConstantToken>,
    macro_trait_methods: Vec<SourceRange>,
}

impl RustDeclarationTokens {
    /// The project-relative path used in the request.
    #[must_use]
    pub const fn path(&self) -> &ProjectPath {
        &self.path
    }

    /// Document version whose opened source was used for range conversion.
    #[must_use]
    pub const fn version(&self) -> i32 {
        self.version
    }

    /// Observations in source order.
    #[must_use]
    pub fn tokens(&self) -> &[RustDeclarationToken] {
        &self.tokens
    }

    /// Macro-tagged functions, parameters and statics in source order, pending separate syntax proof.
    #[must_use]
    pub fn macro_tokens(&self) -> &[RustMacroDeclarationToken] {
        &self.macro_tokens
    }

    /// Macro-tagged constant names in source order, pending separate expansion and owner proof.
    #[must_use]
    pub fn macro_constants(&self) -> &[RustMacroConstantToken] {
        &self.macro_constants
    }

    /// Macro-tagged associated trait method names pending original owner and expansion proof.
    #[must_use]
    pub fn macro_trait_methods(&self) -> &[SourceRange] {
        &self.macro_trait_methods
    }
}

pub(crate) fn offered() -> SemanticTokensClientCapabilities {
    SemanticTokensClientCapabilities {
        requests: SemanticTokensClientCapabilitiesRequests {
            full: Some(SemanticTokensFullOptions::Bool(true)),
            ..SemanticTokensClientCapabilitiesRequests::default()
        },
        token_types: vec![
            SemanticTokenType::VARIABLE,
            SemanticTokenType::PARAMETER,
            SemanticTokenType::FUNCTION,
            SemanticTokenType::METHOD,
            RUST_CONST,
            RUST_STATIC,
        ],
        token_modifiers: vec![
            SemanticTokenModifier::DECLARATION,
            SemanticTokenModifier::DEFINITION,
            MACRO,
            ATTRIBUTE,
            CONSTANT,
            ASSOCIATED,
            TRAIT,
        ],
        formats: vec![TokenFormat::RELATIVE],
        overlapping_token_support: Some(false),
        multiline_token_support: Some(false),
        ..SemanticTokensClientCapabilities::default()
    }
}

#[derive(Debug)]
pub(crate) struct RustTokenLegend<'legend> {
    types: &'legend [SemanticTokenType],
    declarations: u32,
    macro_expansion: u32,
    attribute: u32,
    documentation: u32,
    constant: u32,
    associated: u32,
    trait_method: u32,
    all_modifiers: u32,
}

impl<'legend> RustTokenLegend<'legend> {
    pub(crate) fn new(legend: &'legend SemanticTokensLegend) -> Option<Self> {
        let bits = u32::try_from(legend.token_modifiers.len()).ok()?;
        let all_modifiers = u32::MAX.checked_shr(u32::BITS.checked_sub(bits)?)?;
        let mut declarations = 0;
        let mut macro_expansion = 0;
        let mut attribute = 0;
        let mut documentation = 0;
        let mut constant = 0;
        let mut associated = 0;
        let mut trait_method = 0;
        for (index, modifier) in legend.token_modifiers.iter().enumerate() {
            let bit = 1_u32.checked_shl(u32::try_from(index).ok()?)?;
            if *modifier == MACRO {
                macro_expansion |= bit;
            } else if *modifier == ATTRIBUTE {
                attribute |= bit;
            } else if *modifier == CONSTANT {
                constant |= bit;
            } else if *modifier == TRAIT {
                trait_method |= bit;
            } else if *modifier == ASSOCIATED {
                associated |= bit;
            } else if *modifier == SemanticTokenModifier::DOCUMENTATION {
                documentation |= bit;
            } else if *modifier == SemanticTokenModifier::DECLARATION
                || *modifier == SemanticTokenModifier::DEFINITION
            {
                declarations |= bit;
            }
        }
        (declarations != 0 && macro_expansion != 0).then_some(Self {
            types: &legend.token_types,
            declarations,
            macro_expansion,
            attribute,
            documentation,
            constant,
            associated,
            trait_method,
            all_modifiers,
        })
    }

    fn line_end_placeholder(
        &self,
        token_type: &SemanticTokenType,
        modifiers: u32,
    ) -> Option<LineEndPlaceholder> {
        match (token_type.as_str(), modifiers) {
            ("string" | "comment", 0) => Some(LineEndPlaceholder::BlankLine),
            ("string", mask)
                if mask.is_power_of_two()
                    && (mask == self.macro_expansion || mask == self.attribute) =>
            {
                Some(LineEndPlaceholder::TaggedLineEnd)
            }
            ("comment", mask) if mask.is_power_of_two() && mask == self.documentation => {
                Some(LineEndPlaceholder::TaggedLineEnd)
            }
            _ => None,
        }
    }

    pub(crate) fn convert(
        &self,
        path: ProjectPath,
        version: i32,
        source: &str,
        encoding: PositionEncoding,
        data: &[SemanticToken],
    ) -> Option<RustDeclarationTokens> {
        let index = LineIndex::new(source);
        let mut lines = TokenLines::default();
        let mut tokens = Vec::new();
        let mut macro_tokens = Vec::new();
        let mut macro_constants = Vec::new();
        let mut macro_trait_methods = Vec::new();
        for token in data {
            let token_type = self.types.get(usize::try_from(token.token_type).ok()?)?;
            let modifiers = token.token_modifiers_bitset;
            if modifiers & !self.all_modifiers != 0 {
                return None;
            }
            let placeholder = if token.length == 0 {
                self.line_end_placeholder(token_type, modifiers)
            } else {
                None
            };
            let TokenSpan::Range(range) = lines.advance(&index, encoding, token, placeholder)?
            else {
                continue;
            };
            if modifiers & self.declarations == 0 {
                continue;
            }
            if modifiers & self.macro_expansion != 0 {
                if modifiers & self.attribute == 0 {
                    let kind = if token_type == &SemanticTokenType::FUNCTION {
                        Some(RustMacroDeclarationKind::Function)
                    } else if token_type == &SemanticTokenType::PARAMETER {
                        Some(RustMacroDeclarationKind::Parameter)
                    } else if token_type == &RUST_STATIC {
                        Some(RustMacroDeclarationKind::Static)
                    } else {
                        None
                    };
                    if let Some(kind) = kind {
                        macro_tokens.push(RustMacroDeclarationToken { range, kind });
                    } else if token_type == &RUST_CONST && modifiers & self.constant != 0 {
                        macro_constants.push(RustMacroConstantToken {
                            range,
                            associated: modifiers & self.associated != 0,
                        });
                    } else if token_type == &SemanticTokenType::METHOD
                        && modifiers & self.associated != 0
                        && modifiers & self.trait_method != 0
                    {
                        macro_trait_methods.push(range);
                    }
                }
                continue;
            }
            let kind = match token_type.as_str() {
                "variable" => RustDeclarationKind::Local,
                "parameter" => RustDeclarationKind::Parameter,
                _ => continue,
            };
            tokens.push(RustDeclarationToken { range, kind });
        }
        Some(RustDeclarationTokens {
            path,
            version,
            tokens,
            macro_tokens,
            macro_constants,
            macro_trait_methods,
        })
    }
}

enum TokenSpan {
    Range(SourceRange),
    Placeholder,
}

enum LineEndPlaceholder {
    BlankLine,
    TaggedLineEnd,
}

#[derive(Default)]
struct TokenLines {
    line: u32,
    start_character: u32,
    end_character: u32,
    end_byte: usize,
}

impl TokenLines {
    fn advance(
        &mut self,
        index: &LineIndex<'_>,
        encoding: PositionEncoding,
        token: &SemanticToken,
        placeholder: Option<LineEndPlaceholder>,
    ) -> Option<TokenSpan> {
        // Token starts are delta-encoded from the previous start, while the index
        // converts from the previous end so every source character is scanned once.
        let column = if token.delta_line == 0 {
            self.start_character.checked_add(token.delta_start)?
        } else {
            self.line = self.line.checked_add(token.delta_line)?;
            self.end_byte = index.line_start(self.line).ok()?;
            self.end_character = 0;
            token.delta_start
        };
        if let Some(placeholder) = placeholder {
            // Empty line fragments retain their exact position in the token deltas.
            if matches!(placeholder, LineEndPlaceholder::BlankLine) && column != 0 {
                return None;
            }
            self.end_byte = index.ordered_line_end(
                encoding,
                self.line,
                (self.end_character, self.end_byte),
                column,
            )?;
            self.start_character = column;
            self.end_character = column;
            return Some(TokenSpan::Placeholder);
        }
        let end = column.checked_add(token.length)?;
        let (start_byte, end_byte) = index.ordered_range(
            encoding,
            self.line,
            (self.end_character, self.end_byte),
            (column, end),
        )?;
        self.start_character = column;
        self.end_character = end;
        self.end_byte = end_byte;
        SourceRange::new(
            u64::try_from(start_byte).ok()?,
            u64::try_from(end_byte).ok()?,
        )
        .ok()
        .map(TokenSpan::Range)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_authored_declaration_token_is_retained() {
        let count = 262_145;
        let source = "v".repeat(count);
        let legend = SemanticTokensLegend {
            token_types: vec![SemanticTokenType::VARIABLE],
            token_modifiers: vec![SemanticTokenModifier::DECLARATION, MACRO],
        };
        let mut data = vec![
            SemanticToken {
                delta_line: 0,
                delta_start: 1,
                length: 1,
                token_type: 0,
                token_modifiers_bitset: 1,
            };
            count
        ];
        data[0].delta_start = 0;
        let answer = RustTokenLegend::new(&legend)
            .expect("legend")
            .convert(
                ProjectPath::new("lib.rs").expect("path"),
                7,
                &source,
                PositionEncoding::Utf16,
                &data,
            )
            .expect("all tokens address the opened source");
        assert_eq!(answer.version(), 7);
        assert_eq!(answer.tokens().len(), count);
        assert_eq!(
            answer.tokens().last().expect("last token").range.end(),
            count as u64
        );
    }
}
