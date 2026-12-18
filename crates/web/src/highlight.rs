//! What the client's highlighter answers of a code's text, as the lines a code block draws.

/// The lines of `text`, each as its runs, with the tone each of `runs` gives the run it
/// covers. `runs` are triples, in order and apart: where a run starts and ends, counted in
/// UTF-16 units as the highlighter counts, and its tone. A run no triple covers has none.
#[must_use]
pub fn lines<'a>(text: &'a str, runs: &[u32]) -> Vec<Vec<(Option<u32>, &'a str)>> {
    let mut chars = text.char_indices();
    let (mut unit, mut byte) = (0u32, 0usize);
    let mut at = |target: u32| {
        while unit < target {
            let Some((at, c)) = chars.next() else { break };
            unit += c.len_utf16() as u32;
            byte = at + c.len_utf8();
        }
        byte
    };
    let runs: Vec<_> = (runs.as_chunks::<3>().0.iter())
        .map(|&[from, to, tone]| (at(from), at(to), tone))
        .collect();
    let mut runs = runs.into_iter().peekable();
    let mut out = Vec::new();
    let mut start = 0;
    for line in text.split('\n') {
        let end = start + line.len();
        let mut parts = Vec::new();
        let mut at = start;
        while let Some(&(from, to, tone)) = runs.peek() {
            if from >= end {
                break;
            }
            let from = from.max(at);
            if from > at {
                parts.push((None, &text[at..from]));
            }
            if to.min(end) > from {
                parts.push((Some(tone), &text[from..to.min(end)]));
                at = to.min(end);
            }
            // A run on into the next line gives that line the rest of it.
            if to > end {
                break;
            }
            runs.next();
        }
        if end > at {
            parts.push((None, &text[at..end]));
        }
        out.push(parts);
        start = end + 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_reads_as_lines_of_runs_in_their_tones() {
        // Units and bytes part at a character of two bytes and one of two units: the string's
        // run is units 3 to 8, the comment's 9 to 14, which goes on into the next line.
        let text = "é: \"😀b\" # c\nde";
        let runs = [0, 1, 1, 3, 8, 3, 9, 14, 0];
        assert_eq!(
            lines(text, &runs),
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
            lines("x\n\ny\n", &[]),
            [vec![(None, "x")], vec![], vec![(None, "y")], vec![]]
        );
    }
}
