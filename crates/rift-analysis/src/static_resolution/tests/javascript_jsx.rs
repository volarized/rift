//! A component a tag names is found like any other value name.

use super::{calls, resolution, source_of, target};
use rift_core::ReferenceRole;

#[test]
fn jsx_components_keep_their_rendering_owners() {
    for (language, extension) in [("typescript", "tsx"), ("javascript", "jsx")] {
        let component = "export function Item() { return null; }\nexport default Item;";
        let source = "import { Item } from './item';
            import Default from './item'; import * as ns from './item';
            function Own() { return null; }
            const Arrow = () => null;
            class ClassView { render() { return null; } }
            function render(xs) { return <><Item/><Own><Item/></Own><Default/>
                <Arrow/><ClassView/><ns.Item/>{xs.map(x => <Item/>)}</>; }
            function shadow(Item) { return <Item/>; }
            function div() { return null; } function span() { return null; }
            function intrinsic() { return <><div/><span>text</span></>; }";
        let path = format!("main.{extension}");
        let item = format!("item.{extension}");
        let result = resolution(language, &[(&path, source), (&item, component)], &[]);
        let found = calls(&result, &path).collect::<Vec<_>>();
        for (text, suffix, count) in [
            ("<Item/>", "/item#Item", 3),
            ("<Own>", "/main#Own", 1),
            ("<Default/>", "/item#Item", 1),
            ("<Arrow/>", "/main#Arrow", 1),
            ("<ns.Item/>", "/item#Item", 1),
        ] {
            let matching = found
                .iter()
                .filter(|edge| source_of(edge, source) == text && target(edge).ends_with(suffix))
                .collect::<Vec<_>>();
            assert_eq!(matching.len(), count, "{language}: {text}: {found:?}");
            assert!(
                matching.iter().all(|edge| {
                    edge.edge_from
                        .as_ref()
                        .expect("rendering owner")
                        .as_str()
                        .ends_with("/main#render")
                }),
                "{matching:?}"
            );
        }
        let class_reads = result.occurrences.iter().filter(|edge| {
            edge.role == ReferenceRole::Read && target(edge).ends_with("/main#ClassView")
        });
        let class_reads = class_reads
            .map(|edge| source_of(edge, source))
            .collect::<Vec<_>>();
        assert_eq!(class_reads, ["ClassView"], "{language}");
        assert!(
            !found
                .iter()
                .any(|edge| target(edge).contains("/main#ClassView")),
            "{found:?}"
        );
        // A parameter hides the import, and a lower-case tag names no function.
        let shadow = source.find("function shadow").expect("shadowing function");
        let shadow = u64::try_from(shadow).expect("offset");
        let imported = result.occurrences.iter().filter(|edge| {
            edge.binding.unit().key().as_str() == path && edge.binding.range().start() >= shadow
        });
        let imported = imported.filter(|edge| target(edge).ends_with("/item#Item"));
        assert_eq!(imported.count(), 0, "{language}");
        for owner in ["shadow", "intrinsic"] {
            assert!(
                !found
                    .iter()
                    .any(|edge| edge.edge_from.as_ref().is_some_and(|from| {
                        from.as_str().ends_with(&format!("/main#{owner}"))
                    })),
                "{language}: {found:?}"
            );
        }
    }
}
