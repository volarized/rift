use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// The pieces of `text`, in order.
fn pieces(text: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    for end in cuts(text).into_iter().chain([text.len()]) {
        pieces.push(&text[start..end]);
        start = end;
    }
    pieces
}

/// How many pieces of `edited` the pieces of `text` do not hold.
fn written(text: &str, edited: &str) -> usize {
    let mut stored = BTreeMap::<_, usize>::new();
    for piece in pieces(text) {
        *stored.entry(piece).or_default() += 1;
    }
    pieces(edited)
        .into_iter()
        .filter(|piece| {
            let held = stored
                .get_mut(piece)
                .filter(|count| **count > 0)
                .map(|count| *count -= 1);
            held.is_none()
        })
        .count()
}

/// Texts of about 1 MiB: with lines that all differ, that are sorted, that repeat, and that
/// end in the same long tail.
fn texts() -> [(&'static str, String); 4] {
    let lines = |count: usize, line: &dyn Fn(usize) -> String| (0..count).map(line).collect();
    [
        (
            "functions",
            lines(26_000, &|index| {
                format!("def f{index}():\n    return {index}\n\n")
            }),
        ),
        (
            "sorted",
            lines(32_000, &|index| {
                format!("\"key.{index:07}\": \"word{}\",\n", index % 7)
            }),
        ),
        (
            "equal lines",
            lines(40_000, &|_| "one line of chunked text\n".to_owned()),
        ),
        (
            "long tails",
            lines(700, &|index| format!("{index},{},ok\n", "x".repeat(1_500))),
        ),
    ]
}

/// Pieces hold whole lines and all of the text, and none is longer than the bound.
#[test]
fn pieces_hold_whole_lines_of_the_text() {
    for (name, text) in texts() {
        let pieces = pieces(&text);
        assert_eq!(pieces.concat(), text, "{name}");
        assert!(pieces.len() > 8, "{name}: {}", pieces.len());
        for piece in pieces {
            assert!(piece.ends_with('\n'), "{name}");
            assert!(piece.len() <= PIECE_BYTES_MAX, "{name}: {}", piece.len());
        }
    }
    for whole in ["", "one line", "one line\n"] {
        assert!(cuts(whole).is_empty(), "{whole:?}");
    }
    // No other line is within reach of the second one, so it is a cut.
    assert_eq!(pieces("two\nlines"), ["two\n", "lines"]);
    let line = "word ".repeat(PIECE_BYTES_MAX);
    assert_eq!(pieces(&line), [line.as_str()], "a long line stays whole");
}

/// An edit of one line, wherever it is, leaves all pieces but a few as they were.
#[test]
fn an_edit_moves_the_cuts_near_it_alone() -> TestResult {
    for (name, text) in texts() {
        for place in [0, text.len() / 2, text.len() - 2] {
            let line = text[..place].rfind('\n').map_or(0, |end| end + 1);
            let next = line + text[line..].find('\n').ok_or("a line")? + 1;
            for (edit, edited) in [
                ("insert", [&text[..line], "new\n", &text[line..]].concat()),
                ("change", [&text[..line], "x", &text[line..]].concat()),
                ("remove", [&text[..line], &text[next..]].concat()),
            ] {
                let written = written(&text, &edited);
                assert!(written <= 4, "{name}, {edit} at {line}: {written}");
            }
        }
    }
    Ok(())
}
