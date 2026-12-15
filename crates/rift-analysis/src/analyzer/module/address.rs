//! Public symbol names projected from established module and declaration paths.

use rift_error::{RiftError, errors};
use rift_protocol::{
    identity::{SymbolAddress, SymbolNamespace, SymbolPath},
    read::Language,
};
use rift_syntax::EcmaScriptExtension;
use rift_syntax::ShippedLanguage;
use unicode_normalization::UnicodeNormalization;

pub(in crate::analyzer) fn symbol_address(
    namespace: &SymbolNamespace,
    language: &Language,
    path: &SymbolPath,
) -> Result<SymbolAddress, RiftError> {
    namespace.validate()?;
    let mut module = path.module().to_vec();
    if path.is_file() && ShippedLanguage::of(language).is_some_and(ShippedLanguage::is_ecmascript) {
        let file = module
            .last_mut()
            .expect("file modules contain a filename segment");
        // Extensionless files and JSON modules are imported by their full filename.
        let extension = [
            EcmaScriptExtension::Dmts,
            EcmaScriptExtension::Dcts,
            EcmaScriptExtension::Dts,
            EcmaScriptExtension::Mts,
            EcmaScriptExtension::Cts,
            EcmaScriptExtension::Tsx,
            EcmaScriptExtension::Ts,
            EcmaScriptExtension::Jsx,
            EcmaScriptExtension::Mjs,
            EcmaScriptExtension::Cjs,
            EcmaScriptExtension::Js,
        ]
        .into_iter()
        .find_map(|extension| file.strip_suffix(extension.as_str()))
        .or_else(|| {
            (!file.contains('.') || file.ends_with(EcmaScriptExtension::Json.as_str()))
                .then_some(file.as_str())
        });
        *file = extension
            .ok_or_else(|| errors::analysis::package_input_identity_invalid().error())?
            .to_owned();
        if let SymbolNamespace::Package { manager, name, .. } = namespace
            && manager == "npm"
        {
            module.splice(0..0, name.split('/').map(str::to_owned));
        }
    }
    let members = path
        .declarations()
        .iter()
        .map(|member| {
            if ShippedLanguage::of(language) == Some(ShippedLanguage::Python) {
                member.nfkc().collect()
            } else {
                member.clone()
            }
        })
        .collect();
    let language = Language {
        name: language.name.clone(),
        dialect: None,
    };
    SymbolAddress::new(&language, &SymbolPath::declaration(module, members))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn producer_keeps_owner_selection_outside_logical_address() {
        let language = Language::from_identity_segment("rust").expect("language");
        let path = SymbolPath::declaration(vec!["demo".into()], vec!["load".into()]);
        let owners = [
            SymbolNamespace::Local,
            SymbolNamespace::NamedLocal {
                name: "other".into(),
            },
            SymbolNamespace::registry_package("cargo", "crates.io", "demo").expect("owner"),
        ];
        let identities = owners
            .iter()
            .map(|owner| {
                crate::PackageAnalyzer::symbol_address(&(owner.clone()), &language, &path)
                    .expect("lookup identity")
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(identities.len(), 1);
        for owner in owners {
            assert_eq!(
                symbol_address(&owner, &language, &path)
                    .expect("public address")
                    .as_str(),
                "rift://symbol/rust/demo#load"
            );
        }
    }

    use std::collections::BTreeSet;

    #[test]
    fn producer_normalizes_python_names_and_ecmascript_file_modules() {
        for (language, path, expected) in [
            (
                "python",
                SymbolPath::declaration(vec!["demo".into()], vec!["ﬀ".into()]),
                "rift://symbol/python/demo#ff",
            ),
            (
                "typescript:tsx",
                SymbolPath::file("src/Button.tsx", vec!["Button".into()]),
                "rift://symbol/typescript/src/Button#Button",
            ),
            (
                "javascript",
                SymbolPath::file("src/Badge.jsx", vec!["Badge".into()]),
                "rift://symbol/javascript/src/Badge#Badge",
            ),
            (
                "typescript",
                SymbolPath::file("src/label.d.ts", vec!["label".into()]),
                "rift://symbol/typescript/src/label#label",
            ),
            (
                "java",
                SymbolPath::declaration(vec![], vec!["Main".into(), "main".into()]),
                "rift://symbol/java#Main/main",
            ),
            (
                "javascript",
                SymbolPath::declaration(vec!["demo".into()], vec![String::new()]),
                "rift://symbol/javascript/demo#",
            ),
        ] {
            let language = Language::from_identity_segment(language).expect("source language");
            assert_eq!(
                symbol_address(&SymbolNamespace::Local, &language, &path)
                    .expect("normalized address")
                    .as_str(),
                expected
            );
        }
        let owner = SymbolNamespace::registry_package("npm", "registry.npmjs.org", "@acme/ui")
            .expect("package owner");
        let language = Language::from_identity_segment("typescript:tsx").expect("source language");
        let path = SymbolPath::file("src/Button.tsx", vec!["Button".into()]);
        assert_eq!(
            symbol_address(&owner, &language, &path)
                .expect("package file")
                .as_str(),
            "rift://symbol/typescript/@acme/ui/src/Button#Button"
        );
        let path = SymbolPath::declaration(
            vec!["@acme".into(), "ui".into(), "button.js".into()],
            vec!["Button".into()],
        );
        assert_eq!(
            symbol_address(&owner, &language, &path)
                .expect("authored export subpath")
                .as_str(),
            "rift://symbol/typescript/@acme/ui/button.js#Button"
        );
    }

    #[test]
    fn producer_keeps_file_placement_and_validates_ecmascript_extensions() {
        for (language, path) in [("java", "src/Main.java"), ("python", "scripts/run.py")] {
            let language = Language::from_identity_segment(language).expect("source language");
            let address = symbol_address(
                &SymbolNamespace::Local,
                &language,
                &SymbolPath::file(path, vec!["run".into()]),
            )
            .expect("file symbol");
            assert_eq!(
                address.as_str(),
                format!("rift://symbol/{}/{path}#run", language.name)
            );
        }
        let language = Language::from_identity_segment("typescript").expect("language");
        assert!(
            symbol_address(
                &SymbolNamespace::Local,
                &language,
                &SymbolPath::file("src/Button.unknown", vec!["run".into()])
            )
            .is_err()
        );
        let owner = SymbolNamespace::registry_package("cargo", "crates.io", "demo").expect("owner");
        assert_eq!(
            symbol_address(&owner, &language, &SymbolPath::file("src/main.ts", vec![]))
                .expect("file module")
                .as_str(),
            "rift://symbol/typescript/src/main"
        );
        let owner = SymbolNamespace::NamedLocal {
            name: "INVALID".into(),
        };
        assert!(
            symbol_address(
                &owner,
                &language,
                &SymbolPath::from_module(vec!["demo".into()])
            )
            .is_err()
        );
    }
}
