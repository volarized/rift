//! Keywords and terms interpreted by Rust resolution.

macro_rules! keywords {
    ($($variant:ident => $text:literal),+ $(,)?) => {
        /// Rust keywords and terms interpreted during resolution.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, strum::VariantArray)]
        pub enum RustKeyword {
            $(#[doc = concat!("The `", $text, "` term.")] $variant),+
        }

        impl RustKeyword {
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

keywords! {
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
    Cfg => "cfg",
    CfgAttr => "cfg_attr",
    Allow => "allow",
    Deny => "deny",
    Doc => "doc",
    Forbid => "forbid",
    MacroExport => "macro_export",
    Warn => "warn",
    Ident => "ident",
    Let => "let",
}

#[cfg(test)]
mod tests {
    use super::RustKeyword;
    use strum::VariantArray;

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
