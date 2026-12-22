//! What the client's highlighter answers of a code's text, as the lines a code block draws.

/// The number of lines to keep and the lines that replace the rest. The highlighter
/// gives the count first, then ordered, non-overlapping triples of start and end (in
/// UTF-16 units from the first replaced line) and tone. Until it loads, all text is plain.
pub fn lines<'a, T>(
    text: &'a str,
    runs: impl IntoIterator<Item = u32>,
    mut span: impl FnMut(Option<u32>, &'a str) -> T,
) -> (usize, impl Iterator<Item = Vec<T>>) {
    let mut runs = runs.into_iter();
    let keep = runs.next().unwrap_or_default() as usize;
    let text = text
        .splitn(keep + 1, '\n')
        .last()
        .expect("at least one line");
    let mut chars = text.char_indices();
    let (mut unit, mut byte) = (0u32, 0usize);
    let mut at = move |target: u32| {
        while unit < target {
            let Some((at, c)) = chars.next() else { break };
            unit += c.len_utf16() as u32;
            byte = at + c.len_utf8();
        }
        byte
    };
    let mut runs =
        std::iter::from_fn(move || Some((at(runs.next()?), at(runs.next()?), runs.next()?)))
            .filter(|(from, to, _)| from < to)
            .peekable();
    let mut start = 0;
    let lines = text.split('\n').map(move |line| {
        let end = start + line.len();
        let mut parts = Vec::new();
        let mut at = start;
        while let Some(&(from, to, tone)) = runs.peek() {
            if from >= end {
                break;
            }
            let from = from.max(at);
            if from > at {
                parts.push(span(None, &text[at..from]));
            }
            if to.min(end) > from {
                parts.push(span(Some(tone), &text[from..to.min(end)]));
                at = to.min(end);
            }
            // A run on into the next line gives that line the rest of it.
            if to > end {
                break;
            }
            runs.next();
        }
        if end > at {
            parts.push(span(None, &text[at..end]));
        }
        start = end + 1;
        parts
    });
    (keep, lines)
}

#[cfg(test)]
mod tests {
    use super::lines;

    fn span(tone: Option<u32>, text: &str) -> (Option<u32>, &str) {
        (tone, text)
    }

    #[test]
    fn code_reads_as_lines_of_runs_in_their_tones() {
        // Units and bytes part at a character of two bytes and one of two units: the string's
        // run is units 3 to 8, the comment's 9 to 14, which goes on into the next line.
        let text = "é: \"😀b\" # c\nde";
        let runs = [0, 0, 1, 1, 3, 8, 3, 9, 14, 0];
        assert_eq!(
            lines(text, runs, span).1.collect::<Vec<_>>(),
            [
                vec![
                    (Some(1), "é"),
                    (None, ": "),
                    (Some(3), "\"😀b\""),
                    (None, " "),
                    (Some(0), "# c"),
                ],
                vec![(Some(0), "d"), (None, "e")],
            ]
        );
        assert_eq!(
            lines("x\n\ny\n", [], span).1.collect::<Vec<_>>(),
            [vec![(None, "x")], vec![], vec![(None, "y")], vec![]]
        );
    }

    #[test]
    fn a_token_on_only_the_low_surrogate_does_not_repeat_plain_text() {
        // Crystal colours only the low surrogate of an escaped emoji.
        let text = "\\😀 ";
        let (_, changed) = lines(text, [0, 2, 3, 0], span);
        assert_eq!(changed.collect::<Vec<_>>(), [vec![(None, text)]]);
    }

    #[test]
    fn a_recoloured_tail_counts_units_from_its_first_line() {
        let text = "😀\r\n\né /*a\r\n\n😀*/\r end\n";
        let (keep, changed) = lines(text, [2, 2, 12, 1], span);
        assert_eq!(keep, 2);
        assert_eq!(
            changed.collect::<Vec<_>>(),
            [
                vec![(None, "é "), (Some(1), "/*a\r")],
                vec![],
                vec![(Some(1), "😀*/"), (None, "\r end")],
                vec![],
            ]
        );
    }
}
