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
            const Arrow = () => null; const Copy = Own;
            class ClassView { render() { return null; } }
            function render(xs) { return <><Item/><Own><Item/></Own><Default/>
                <Arrow/><Copy/><ClassView/><ns.Item/>{xs.map(x => <Item/>)}</>; }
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
            ("<Copy/>", "/main#Own", 1),
            ("<ClassView/>", "/main#ClassView", 1),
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
        // The call stands beside the read of the name.
        let class_reads = result.occurrences.iter().filter(|edge| {
            edge.role == ReferenceRole::Read && target(edge).ends_with("/main#ClassView")
        });
        let class_reads = class_reads
            .map(|edge| source_of(edge, source))
            .collect::<Vec<_>>();
        assert_eq!(class_reads, ["ClassView"], "{language}");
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

#[test]
fn class_tags_follow_the_same_targets_as_new_after_edits() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    let source = "import Default, { View } from './view'; import * as ns from './view';
        class One {} const Held = class {};
        export function Page() { return <><View/><Default/><ns.View/><View<One>/><Held/></>; }
        export function made() { new View(); new Default(); new ns.View(); new View<One>(); new Held(); }";
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for component in [
        "export class View<T> { render() { return null; } } export default View;",
        "export class View<T> { constructor() {} render() { return null; } } export default View;",
        "export const View = class<T> { render() { return null; } }; export default View;",
        "export class View<T> { render() { return null; } } export default View;",
    ] {
        let sources = [("main.tsx", source), ("view.tsx", component)];
        let parsed = parse_sources(&sources);
        let mut cold =
            resolution_from_parsed("typescript", &sources, &[], &parsed, &resolve_unshared);
        let mut warm = resolution_from_parsed(
            "typescript",
            &sources,
            &[],
            &parsed,
            &|graph, documents, namespace| {
                crate::static_resolution::resolve_reusing(
                    graph,
                    documents,
                    &[],
                    namespace,
                    previous.as_deref(),
                )
            },
        );
        previous = warm.replay.take();
        cold.replay = None;
        assert_eq!(format!("{warm:?}"), format!("{cold:?}"));
        let found = calls(&warm, "main.tsx").collect::<Vec<_>>();
        let by_owner = |owner: &str| {
            found
                .iter()
                .filter(|edge| {
                    edge.edge_from
                        .as_ref()
                        .is_some_and(|from| from.as_str().ends_with(owner))
                })
                .map(|edge| target(edge))
                .collect::<Vec<_>>()
        };
        let rendered = by_owner("#Page");
        assert_eq!(rendered.len(), 5, "{found:?}");
        assert_eq!(rendered, by_owner("#made"));
    }
}
