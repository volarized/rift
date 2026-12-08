/// Sorts vocabulary tables during constant evaluation, before any lookup runs.
pub(crate) const fn sorted_text_table<T: Copy, const N: usize>(
    mut table: [(&str, T); N],
) -> [(&str, T); N] {
    let mut i = 1;
    while i < N {
        let mut j = i;
        while j > 0 && text_less(table[j].0, table[j - 1].0) {
            table.swap(j, j - 1);
            j -= 1;
        }
        i += 1;
    }
    let mut i = 1;
    while i < N {
        assert!(
            text_less(table[i - 1].0, table[i].0),
            "duplicate text enum spelling"
        );
        i += 1;
    }
    table
}

const fn text_less(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    let mut i = 0;
    while i < left.len() && i < right.len() {
        if left[i] != right[i] {
            return left[i] < right[i];
        }
        i += 1;
    }
    left.len() < right.len()
}

#[cfg(test)]
#[test]
fn text_table_rejects_duplicates_and_looks_up_spellings() {
    const SPELLINGS: [(&str, u8); 5] = [("abc", 1), ("z", 2), ("ab", 3), ("a", 4), ("A", 5)];
    const TABLE: [(&str, u8); 5] = sorted_text_table(SPELLINGS);
    assert_eq!(TABLE, [("A", 5), ("a", 4), ("ab", 3), ("abc", 1), ("z", 2)]);
    for (spelling, value) in SPELLINGS {
        let found = TABLE
            .binary_search_by_key(&spelling, |&(text, _)| text)
            .ok()
            .map(|index| TABLE[index].1);
        assert_eq!(found, Some(value));
    }
    assert!(
        TABLE
            .binary_search_by_key(&"absent", |&(text, _)| text)
            .is_err()
    );
    assert!(
        std::panic::catch_unwind(|| sorted_text_table([("a", 1), ("z", 2), ("a", 3)])).is_err()
    );
}
