//! A public Python class publishes the members it inherits from a private class another
//! module defines, at that class.

use rift_syntax::ShippedLanguage;

use super::super::PackageAnalysis;
use super::super::fixture::package_analysis;

const IMPL: &str = "class _Base:
    def run(self): pass
    def _helper(self): pass

class _Unused:
    def hidden(self): pass
";

/// `pkg/_impl.py` with `client` as `pkg/client.py`.
fn package(client: &str) -> PackageAnalysis {
    package_analysis(
        ShippedLanguage::Python,
        vec![
            ("pkg/__init__.py", ""),
            ("pkg/_impl.py", IMPL),
            ("pkg/client.py", client),
        ],
    )
}

/// Asserts each member of `pkg/_impl.py`'s private classes keeps its defining class as
/// owner, with the publication `public` gives it.
fn assert_impl_members(analysis: &PackageAnalysis, public: &[(&str, bool)]) {
    let held = analysis
        .files()
        .iter()
        .find(|held| held.file().path().as_str() == "pkg/_impl.py")
        .expect("the private module");
    for &(name, expected) in public {
        let (owner, _) = name.rsplit_once('.').expect("a member");
        let member = held
            .file()
            .syntax()
            .symbols()
            .iter()
            .find(|symbol| symbol.qualified_name == name)
            .expect(name);
        assert_eq!(member.container.as_deref(), Some(owner), "{name}");
        assert_eq!(held.is_public(name), expected, "{name}");
    }
}

const PUBLISHED: [(&str, bool); 3] = [
    ("_Base.run", true),
    ("_Base._helper", false),
    ("_Unused.hidden", false),
];

#[test]
fn a_base_imported_by_name_publishes_its_public_members() {
    let analysis =
        package("from ._impl import _Base\n\nclass Client(_Base):\n    def close(self): pass\n");
    assert_impl_members(&analysis, &PUBLISHED);
}

#[test]
fn an_aliased_base_import_publishes_its_public_members() {
    let analysis = package(
        "from ._impl import _Base as Base\n\nclass Client(Base):\n    def close(self): pass\n",
    );
    assert_impl_members(&analysis, &PUBLISHED);
}

#[test]
fn a_module_attribute_base_publishes_its_public_members() {
    let analysis =
        package("from . import _impl\n\nclass Client(_impl._Base):\n    def close(self): pass\n");
    assert_impl_members(&analysis, &PUBLISHED);
}

#[test]
fn a_base_reexported_by_the_package_publishes_its_public_members() {
    let analysis = package_analysis(
        ShippedLanguage::Python,
        vec![
            ("pkg/__init__.py", "from ._impl import _Base\n"),
            ("pkg/_impl.py", IMPL),
            (
                "pkg/client.py",
                "from pkg import _Base\n\nclass Client(_Base):\n    def close(self): pass\n",
            ),
        ],
    );
    assert_impl_members(&analysis, &PUBLISHED);
}

#[test]
fn a_private_base_chain_across_modules_publishes_each_public_member() {
    let analysis = package(
        "from ._impl import _Base\n\nclass _Middle(_Base):\n    def step(self): pass\n\n\
         class Client(_Middle):\n    def close(self): pass\n",
    );
    assert_impl_members(&analysis, &PUBLISHED);
    let held = analysis
        .files()
        .iter()
        .find(|held| held.file().path().as_str() == "pkg/client.py")
        .expect("the public module");
    assert!(held.is_public("_Middle.step"));
    assert!(held.is_public("Client.close"));
}

#[test]
fn a_private_base_only_a_private_class_extends_keeps_its_members_private() {
    let analysis = package("from ._impl import _Base\n\nclass _Hidden(_Base):\n    pass\n");
    assert_impl_members(&analysis, &[("_Base.run", false), ("_Base._helper", false)]);
}

#[test]
fn a_base_reached_through_an_imported_module_path_publishes_its_public_members() {
    let analysis =
        package("import pkg._impl\n\nclass Client(pkg._impl._Base):\n    def close(self): pass\n");
    assert_impl_members(&analysis, &PUBLISHED);
}

#[test]
fn a_subscripted_base_publishes_the_public_members_of_the_class_it_subscripts() {
    let analysis = package(
        "from ._impl import _Base\n\nclass Client(_Base[dict[str, int]]):\n    def close(self): pass\n",
    );
    assert_impl_members(&analysis, &PUBLISHED);
}

#[test]
fn an_import_after_a_class_of_the_same_name_binds_the_base() {
    let analysis = package(
        "class _Base:\n    def local(self): pass\n\nfrom ._impl import _Base\n\n\
         class Client(_Base):\n    def close(self): pass\n",
    );
    assert_impl_members(&analysis, &PUBLISHED);
}

#[test]
fn a_class_after_an_import_of_the_same_name_binds_the_base() {
    let analysis = package(
        "from ._impl import _Base\n\nclass _Base:\n    def local(self): pass\n\n\
         class Client(_Base):\n    def close(self): pass\n",
    );
    assert_impl_members(&analysis, &[("_Base.run", false), ("_Base._helper", false)]);
    let held = analysis
        .files()
        .iter()
        .find(|held| held.file().path().as_str() == "pkg/client.py")
        .expect("the public module");
    assert!(held.is_public("_Base.local"));
}

#[test]
fn a_later_import_rebinding_a_local_class_name_binds_the_imported_base() {
    let analysis = package(
        "class _Base:\n    def local(self): pass\n\nfrom ._impl import _Base\n\n\
         class Client(_Base):\n    def close(self): pass\n",
    );
    assert_impl_members(&analysis, &PUBLISHED);
    let held = analysis
        .files()
        .iter()
        .find(|held| held.file().path().as_str() == "pkg/client.py")
        .expect("the public module");
    for (name, owner, public) in [
        ("_Base.local", "_Base", false),
        ("Client.close", "Client", true),
    ] {
        let member = held
            .file()
            .syntax()
            .symbols()
            .iter()
            .find(|symbol| symbol.qualified_name == name)
            .expect(name);
        assert_eq!(member.container.as_deref(), Some(owner), "{name}");
        assert_eq!(held.is_public(name), public, "{name}");
    }
}
