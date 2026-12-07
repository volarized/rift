//! Keywords and terms interpreted by Rust resolution.

macro_rules! terms {
    ($name:ident; $($variant:ident $(($constant:ident))? => $text:literal),+ $(,)?) => {
        /// Rust language constructs interpreted during resolution.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, strum::VariantArray)]
        pub enum $name {
            $(#[doc = concat!("The `", $text, "` term.")] $variant),+
        }

        impl $name {
            $($(
                /// Authored spelling for use in token slice patterns.
                pub const $constant: &'static str = Self::$variant.as_str();
            )?)+

            /// Returns the authored spelling.
            #[must_use]
            #[inline]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }

            /// Parses a recognized keyword or term.
            #[must_use]
            pub fn parse(text: &str) -> Option<Self> {
                match text { $($text => Some(Self::$variant),)+ _ => None }
            }

            /// Compares one term without classifying unrelated text.
            #[must_use]
            #[inline]
            pub fn matches(self, text: &str) -> bool {
                self.as_str() == text
            }
        }
    };
}

terms! { RustKeyword;
    Crate => "crate",
    SelfValue => "self",
    Super => "super",
    SelfType => "Self",
    Pub => "pub",
    Main => "main",
    Placeholder => "_",
    Box => "Box",
    Rc => "Rc",
    Arc => "Arc",
    Pin => "Pin",
    Ident => "ident",
    Const => "const",
    Impl => "impl",
    Trait => "trait",
    Move => "move",
    Unsafe => "unsafe",
    Where => "where",
    Deref => "Deref",
    DerefMut => "DerefMut",
    Target => "Target",
    Type => "type",
    Clone => "clone",
    PubCrate => "pub(crate)",
    PubSuper => "pub(super)",
    PubSelf => "pub(self)",
    Private => "private",
    LocalInnerMacros(LOCAL_INNER_MACROS) => "local_inner_macros",
    RawLocalInnerMacros => "r#local_inner_macros",
    Not => "not",
    Note => "note",
    Docsrs(DOCSRS) => "docsrs",
    Mut => "mut",
    As => "as",
    PubIn => "pub(in ",
    Let => "let",
    Ops => "ops",
    Array(ARRAY) => "array",
}

terms! { RustAttribute;
    Cfg(CFG) => "cfg",
    CfgAttr(CFG_ATTR) => "cfg_attr",
    Allow(ALLOW) => "allow",
    Deny(DENY) => "deny",
    Doc(DOC) => "doc",
    Forbid(FORBID) => "forbid",
    MacroExport(MACRO_EXPORT) => "macro_export",
    Warn(WARN) => "warn",
    RawMacroExport(RAW_MACRO_EXPORT) => "r#macro_export",
    Expect(EXPECT) => "expect",
    Deprecated(DEPRECATED) => "deprecated",
    NoImplicitPrelude(NO_IMPLICIT_PRELUDE) => "no_implicit_prelude",
    Path(PATH) => "path",
    MacroUse(MACRO_USE) => "macro_use",
    Rustfmt(RUSTFMT) => "rustfmt",
    Skip(SKIP) => "skip",
    LinkName(LINK_NAME) => "link_name",
    Derive(DERIVE) => "derive",
    Inline(INLINE) => "inline",
    MustUse(MUST_USE) => "must_use",
    Repr(REPR) => "repr",
    Cold(COLD) => "cold",
    TrackCaller(TRACK_CALLER) => "track_caller",
    NonExhaustive(NON_EXHAUSTIVE) => "non_exhaustive",
    NoStd(NO_STD) => "no_std",
    ProcMacro(PROC_MACRO) => "proc_macro",
    ProcMacroDerive(PROC_MACRO_DERIVE) => "proc_macro_derive",
    ProcMacroAttribute(PROC_MACRO_ATTRIBUTE) => "proc_macro_attribute",
    Test(TEST) => "test",
    Feature(FEATURE) => "feature",
}

#[cfg(test)]
mod tests {
    use super::{RustAttribute, RustKeyword};
    use strum::VariantArray;

    #[test]
    fn rust_attributes_round_trip_and_reject_unknown() {
        for attribute in RustAttribute::VARIANTS {
            assert_eq!(RustAttribute::parse(attribute.as_str()), Some(*attribute));
            assert!(attribute.matches(attribute.as_str()));
            assert!(!attribute.matches("unknown Rust attribute"));
        }
        assert_eq!(RustAttribute::parse("unknown Rust attribute"), None);
    }

    #[test]
    fn rust_keywords_round_trip_and_reject_unknown() {
        for keyword in RustKeyword::VARIANTS {
            assert_eq!(RustKeyword::parse(keyword.as_str()), Some(*keyword));
            assert!(keyword.matches(keyword.as_str()));
            assert!(!keyword.matches("unknown Rust term"));
        }
        assert_eq!(RustKeyword::parse("unknown Rust term"), None);
    }
}
