//! The place of every syntax element inside the declaration or unit that holds it.

use std::collections::BTreeMap;

use super::{SyntaxDocument, SyntaxSymbol};

/// What holds one syntax element: a declaration, named by its position in
/// [`SyntaxDocument::symbols`], or the unit when no declaration's item subtree holds the syntax element.
/// The unit's file syntax element, which spans the whole unit outside the syntax element table, is syntax element 0 of the
/// unit.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum SyntaxHolder {
    /// The declaration at this position of the document's symbols.
    Declaration(usize),
    /// The source unit: the file's root and every syntax element outside each declaration.
    Unit,
}

/// Where one syntax element sits: its holder, its pre-order index inside the holder, and the
/// index of its parent inside the same holder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SyntaxPlace {
    /// The declaration or unit that holds the syntax element.
    pub holder: SyntaxHolder,
    /// Pre-order position inside the holder: 0 for a declaration's item syntax element, 1 for the
    /// unit's root after its file syntax element at 0, counting no syntax element of a nested declaration's item
    /// subtree.
    pub index: usize,
    /// `index` of the syntax element's parent inside the same holder: the file syntax element for the unit's
    /// root, `None` for a declaration's item syntax element.
    pub parent: Option<usize>,
}

impl SyntaxDocument {
    /// Places every syntax element of [`Self::syntax elements`], in the same order.
    ///
    /// A declaration holds the item subtree rooted at its item syntax element: the outermost syntax element that
    /// spans its `item_range` and, when the provider names one, has its `syntax_element_kind`. A syntax element
    /// belongs to the nearest declaration whose item syntax element encloses it, so a nested
    /// declaration's subtree counts toward the nested declaration alone; a syntax element no item syntax element
    /// encloses belongs to the unit, whose syntax elements count from 1 after the file syntax element. `holds`
    /// selects the declarations that hold syntax elements at all, so a declaration without an
    /// established identity leaves its syntax elements to the enclosing holder. Two declarations naming one item syntax element give it to the first.
    #[must_use]
    pub fn syntax_element_places(
        &self,
        holds: impl Fn(usize, &SyntaxSymbol) -> bool,
    ) -> Vec<SyntaxPlace> {
        if self.facts().syntax_elements().is_none() {
            return Vec::new();
        }
        SyntaxPlaces::capture(self.syntax_elements(), self.symbols()).number(
            self.symbols(),
            self.symbols().iter(),
            holds,
        )
    }
}

/// Package-only preorder data. One shared allocation holds the element count,
/// one-based parents, one root per original declaration and the identifier
/// positions inside macro calls that placement can turn into declarations.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SyntaxPlaces(Option<std::sync::Arc<[u32]>>);

impl SyntaxPlaces {
    /// Whether the package parser captured positions before releasing its tree.
    #[must_use]
    pub const fn captured(&self) -> bool {
        self.0.is_some()
    }

    pub(super) const fn is_empty(&self) -> bool {
        !self.captured()
    }

    pub(super) fn capture(elements: &[super::SyntaxElement], symbols: &[SyntaxSymbol]) -> Self {
        let position = |n| u32::try_from(n).expect("syntax positions fit the parser's byte domain");
        let mut spans = BTreeMap::new();
        for (index, symbol) in symbols.iter().enumerate() {
            spans
                .entry(symbol.item_range)
                .or_insert_with(Vec::new)
                .push(index);
        }
        let roots = 1 + elements.len();
        let mut data = vec![0; roots + symbols.len()];
        data[0] = position(elements.len());
        let mut invocation_end = 0;
        for (index, element) in elements.iter().enumerate() {
            data[index + 1] = element.parent.map_or(0, |parent| position(parent + 1));
            if let Some(matches) = spans.get(&element.range) {
                for &slot in matches {
                    if data[roots + slot] == 0
                        && symbols[slot]
                            .syntax_element_kind
                            .is_none_or(|kind| element.kind == kind)
                    {
                        data[roots + slot] = position(index + 1);
                    }
                }
            }
            if element.kind == "macro_invocation" {
                invocation_end = invocation_end.max(element.range.end);
            } else if element.kind == "identifier" && element.range.end <= invocation_end {
                data.extend([
                    u32::try_from(element.range.start).expect("parser byte"),
                    u32::try_from(element.range.end).expect("parser byte"),
                    position(index + 1),
                ]);
            }
        }
        Self(Some(data.into()))
    }

    pub(crate) fn valid(&self, source: &str, limits: crate::SyntaxLimits, symbols: usize) -> bool {
        let Some(data) = self.0.as_deref() else {
            return true;
        };
        let Some((&count, rest)) = data.split_first() else {
            return false;
        };
        let n = count as usize;
        if n > limits.syntax_elements_max() || n > rest.len() {
            return false;
        }
        let (parents, rest) = rest.split_at(n);
        if rest.len() < symbols {
            return false;
        }
        let (roots, extra) = rest.split_at(symbols);
        let mut depths = vec![0usize];
        for &parent in parents {
            let Some(&depth) = depths.get(parent as usize) else {
                return false;
            };
            if depth > limits.syntax_depth_max() {
                return false;
            }
            depths.push(depth + 1);
        }
        roots.iter().all(|&root| root <= count)
            && extra.len().is_multiple_of(3)
            && extra.len() / 3 <= n
            && extra.as_chunks::<3>().0.iter().all(|row| {
                row[2] > 0
                    && row[2] <= count
                    && crate::restore::range(
                        source,
                        super::ByteRange {
                            start: row[0].into(),
                            end: row[1].into(),
                        },
                    )
                    .is_ok()
            })
    }

    pub(super) fn heap_bytes(&self) -> usize {
        self.0.as_deref().map_or(0, std::mem::size_of_val)
    }

    fn number<'a>(
        &self,
        original: &[SyntaxSymbol],
        selected: impl Iterator<Item = &'a SyntaxSymbol>,
        holds: impl Fn(usize, &SyntaxSymbol) -> bool,
    ) -> Vec<SyntaxPlace> {
        fn key(
            symbol: &SyntaxSymbol,
        ) -> (
            super::ByteRange,
            &str,
            Option<&str>,
            Option<super::ByteRange>,
        ) {
            (
                symbol.item_range,
                &symbol.qualified_name,
                symbol.syntax_element_kind,
                symbol.name_range,
            )
        }
        let Some(data) = self.0.as_deref() else {
            return Vec::new();
        };
        let (parents, rest) = data[1..].split_at(data[0] as usize);
        let Some((roots, extra)) = rest.split_at_checked(original.len()) else {
            return Vec::new();
        };
        let parsed = original
            .iter()
            .map(key)
            .zip(roots.iter().copied())
            .collect::<BTreeMap<_, _>>();
        let identifiers = extra
            .as_chunks::<3>()
            .0
            .iter()
            .map(|row| {
                (
                    super::ByteRange {
                        start: row[0].into(),
                        end: row[1].into(),
                    },
                    row[2],
                )
            })
            .collect::<BTreeMap<_, _>>();
        let mut items = BTreeMap::new();
        for (index, symbol) in selected.enumerate() {
            if !holds(index, symbol) {
                continue;
            }
            let root = if symbol.is_rust_library_root() || symbol.is_rust_module_source() {
                Some(1)
            } else if symbol.syntax_element_kind == Some("identifier")
                && !parsed.contains_key(&key(symbol))
            {
                identifiers.get(&symbol.item_range).copied()
            } else {
                parsed.get(&key(symbol)).copied()
            };
            if let Some(position) = root.and_then(|n| n.checked_sub(1)) {
                items.entry(position as usize).or_insert(index);
            }
        }
        let mut counts: BTreeMap<SyntaxHolder, usize> = BTreeMap::new();
        let mut places: Vec<SyntaxPlace> = Vec::with_capacity(parents.len());
        for (position, parent) in parents.iter().enumerate() {
            let enclosing = (*parent as usize)
                .checked_sub(1)
                .filter(|parent| *parent < position)
                .map(|parent| places[parent]);
            let holder = items.get(&position).map_or_else(
                || enclosing.map_or(SyntaxHolder::Unit, |parent| parent.holder),
                |declaration| SyntaxHolder::Declaration(*declaration),
            );
            let count = counts
                .entry(holder)
                .or_insert(usize::from(holder == SyntaxHolder::Unit));
            let index = *count;
            *count += 1;
            let parent = match enclosing {
                Some(parent) if parent.holder == holder && index != 0 => Some(parent.index),
                None if holder == SyntaxHolder::Unit => Some(0),
                _ => None,
            };
            places.push(SyntaxPlace {
                holder,
                index,
                parent,
            });
        }
        places
    }
}

impl super::SyntaxFacts {
    /// Shared package positions, empty on ordinary workspace facts.
    #[must_use]
    pub const fn places(&self) -> &SyntaxPlaces {
        &self.places
    }

    /// Numbers the original elements inside declarations in placement order.
    #[must_use]
    pub fn placed_element_places<'a>(
        &self,
        selected: impl Iterator<Item = &'a SyntaxSymbol>,
        holds: impl Fn(usize, &SyntaxSymbol) -> bool,
    ) -> Vec<SyntaxPlace> {
        self.places.number(self.symbols(), selected, holds)
    }
}

#[cfg(test)]
mod tests {
    use super::{SyntaxHolder, SyntaxPlace};
    use crate::{SyntaxLimits, SyntaxSource, registry};

    const NESTED: &str = "/// Lamp.\npub mod lamp {\n    /// Light.\n    pub fn light() -> u8 {\n        1\n    }\n}\n\npub fn dim() {}\n";

    fn document(source: &str) -> crate::SyntaxDocument {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::document").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let path = rift_core::ProjectPath::new("src/lib.rs").expect("path");
        registry::provider_for_extension("rs")
            .expect("the Rust provider claims rs")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("the fixture parses")
    }

    #[test]
    fn only_package_placement_shares_a_parent_table() {
        let parsed = document(NESTED);
        assert!(!parsed.clone().into_facts().places().captured());
        let shared = parsed.shared_facts().into_package_facts();
        let facts = parsed.into_package_facts();
        assert_eq!(shared.places(), facts.places());
        let cloned = (*facts).clone();
        assert!(std::sync::Arc::ptr_eq(
            facts.places().0.as_ref().expect("captured places"),
            cloned.places().0.as_ref().expect("captured places")
        ));
        let mut symbols = facts.symbols().to_vec();
        let mut other = symbols[0].clone();
        other.qualified_name.push_str("_other");
        symbols.insert(0, other);
        let places = facts.placed_element_places(symbols.iter(), |_, _| true);
        assert!(
            places
                .iter()
                .any(|place| place.holder == SyntaxHolder::Declaration(1))
        );
        assert!(
            !places
                .iter()
                .any(|place| place.holder == SyntaxHolder::Declaration(0))
        );
    }

    fn holder_of(document: &crate::SyntaxDocument, name: &str) -> SyntaxHolder {
        let position = document
            .symbols()
            .iter()
            .position(|symbol| symbol.name == name)
            .expect("the fixture declares the name");
        SyntaxHolder::Declaration(position)
    }

    /// Each declaration numbers its own item subtree from its item syntax element at 0, a nested
    /// declaration's subtree counts toward the nested declaration alone, and the unit numbers
    /// what no declaration holds from its root at 1, after its file syntax element at 0.
    #[test]
    fn every_syntax_element_is_numbered_inside_the_declaration_or_unit_that_holds_it() {
        let document = document(NESTED);
        let places = document.syntax_element_places(|_, _| true);
        assert_eq!(places.len(), document.syntax_elements().len());
        let (lamp, light, dim) = (
            holder_of(&document, "lamp"),
            holder_of(&document, "light"),
            holder_of(&document, "dim"),
        );
        for (holder, first) in [(SyntaxHolder::Unit, 1), (lamp, 0), (light, 0), (dim, 0)] {
            let indexes: Vec<usize> = places
                .iter()
                .filter(|place| place.holder == holder)
                .map(|place| place.index)
                .collect();
            assert_eq!(
                indexes,
                (first..first + indexes.len()).collect::<Vec<_>>(),
                "{holder:?} counts its own syntax elements in pre-order from {first}"
            );
        }
        let syntax_element_of = |kind: &str, text: &str| {
            let start = u64::try_from(NESTED.find(text).expect("fixture text")).expect("offset");
            document
                .syntax_elements()
                .iter()
                .position(|syntax_element| {
                    syntax_element.kind == kind && syntax_element.range.start == start
                })
                .expect("the fixture holds the syntax element")
        };
        assert_eq!(
            places[0],
            SyntaxPlace {
                holder: SyntaxHolder::Unit,
                index: 1,
                parent: Some(0)
            },
            "the root follows the file syntax element"
        );
        let light_item = places[syntax_element_of("function_item", "pub fn light")];
        assert_eq!((light_item.holder, light_item.index), (light, 0));
        assert_eq!(
            light_item.parent, None,
            "an item syntax element has no parent inside its holder"
        );
        let body = places[syntax_element_of("block", "{\n        1")];
        assert_eq!(body.holder, light);
        assert_eq!(
            places[syntax_element_of("integer_literal", "1\n")].parent,
            Some(body.index),
            "a parent is named by its index inside the same holder"
        );
        let doc = places[syntax_element_of("line_comment", "/// Light.")];
        assert_eq!(
            doc.holder, lamp,
            "documentation outside the nested item syntax element stays with the enclosing declaration"
        );
        assert_eq!(
            places[syntax_element_of("line_comment", "/// Lamp.")].holder,
            SyntaxHolder::Unit
        );
    }

    /// A declaration that holds no syntax elements leaves its subtree to the enclosing holder.
    #[test]
    fn a_declaration_that_holds_no_syntax_elements_leaves_them_to_the_enclosing_holder() {
        let document = document(NESTED);
        let light = holder_of(&document, "light");
        let places = document.syntax_element_places(|_, symbol| symbol.name != "light");
        assert!(places.iter().all(|place| place.holder != light));
        let lamp = holder_of(&document, "lamp");
        let lamp_count = places.iter().filter(|place| place.holder == lamp).count();
        let all = document.syntax_element_places(|_, _| true);
        assert!(
            lamp_count > all.iter().filter(|place| place.holder == lamp).count(),
            "the light subtree is numbered inside lamp once light holds nothing"
        );
    }
}
