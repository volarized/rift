//! Python initializer keywords reference only fields annotated with a builtin type, and
//! only in a call to the generated initializer.

use super::*;
use rift_protocol::read::EdgeKind;

#[test]
fn package_python_dataclass_keywords_need_a_builtin_field_annotation() {
    const SOURCE: &str = concat!(
        "from dataclasses import dataclass\n",
        "class Label:\n    pass\n",
        "@dataclass\nclass Point:\n    pair: tuple\n    kind: type\n    label: Label\n",
        "def helper(pair): return pair\n",
        "def make(): return Point(pair=helper(pair=()), kind=int, label=Label())\n",
    );
    let publication = publication(&[("click.py", SOURCE)], None, &["click"]);
    let mut keywords = publication
        .edges
        .iter()
        .filter(|edge| edge.kinds == [EdgeKind::Reads] && edge.from.as_str().ends_with("#make"))
        .filter_map(|edge| {
            let site = edge.occurrence.as_ref()?;
            let start = usize::try_from(site.range.start).expect("start");
            let end = usize::try_from(site.range.end).expect("end");
            Some((&SOURCE[start..end], edge.to.as_str()))
        })
        .filter(|(_, to)| to.contains("#Point/"))
        .collect::<Vec<_>>();
    keywords.sort_unstable();
    assert_eq!(
        keywords,
        [
            ("kind", "rift://symbol/pypi/click/~/python/click#Point/kind"),
            ("pair", "rift://symbol/pypi/click/~/python/click#Point/pair"),
        ],
    );
}
