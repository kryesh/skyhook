//! Text the run recorded set into a Markdown document, read as CommonMark parses it. The run's
//! agents wrote it from what the target holds, so it never reshapes the document around it or
//! leads its reader anywhere: its headings sit below the document's, raw HTML, links and
//! images show as written, a code block it leaves open is closed before the document goes on,
//! and text set within a line pairs no delimiter with the line around it.

use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, LinkType, Tag, TagEnd};

fn events(text: &str) -> Vec<(Event<'_>, Range<usize>)> {
    skyhook_markdown::events(text).collect()
}

/// Whether the character at byte `at` is backslash-escaped.
fn escaped(text: &str, at: usize) -> bool {
    text[..at].bytes().rev().take_while(|b| *b == b'\\').count() % 2 == 1
}

/// Where recorded text is set.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Setting {
    /// As blocks of its own.
    Blocks,
    /// Within a line.
    Line,
}

fn autolink(event: &Event) -> bool {
    matches!(
        event,
        Event::Start(Tag::Link {
            link_type: LinkType::Autolink | LinkType::Email,
            ..
        })
    )
}

/// The bytes of `text` from `from` that read as markup its document must not take from it:
/// every ASCII punctuation character of raw HTML, so it shows as written; outside code, each
/// bracket and each autolink's opening, so it holds no link, image or definition of one; and
/// within a line, each backtick outside code and each emphasis delimiter forming no emphasis of
/// its own, so it pairs with nothing around it.
fn exposed(text: &str, from: usize, setting: Setting) -> Vec<usize> {
    let events = events(text);
    let bytes = text.as_bytes();
    // Code and autolinks read their contents verbatim, escapes included. They never nest or
    // overlap, so in document order their ranges are ordered by start.
    let verbatim: Vec<&Range<usize>> = (events.iter())
        .filter(|(event, _)| {
            matches!(event, Event::Code(_) | Event::Start(Tag::CodeBlock(_))) || autolink(event)
        })
        .map(|(_, range)| range)
        .collect();
    let shielded = |at: &usize| {
        let after = verbatim.partition_point(|range| range.start <= *at);
        after > 0 && verbatim[after - 1].contains(at)
    };
    let html = (events.iter())
        .filter(|(event, _)| matches!(event, Event::Html(_) | Event::InlineHtml(_)))
        .flat_map(|(_, range)| range.clone())
        .filter(|at| bytes[*at].is_ascii_punctuation());
    let opened = (events.iter().filter(|(event, _)| autolink(event))).map(|(_, range)| range.start);
    let brackets = text.match_indices(['[', ']']).map(|(at, _)| at);
    let mut open: Vec<usize> = brackets.collect();
    if setting == Setting::Line {
        open.extend(text.match_indices('`').map(|(at, _)| at));
        let delimiters = (events.iter())
            .filter(|(event, _)| matches!(event, Event::Text(_)))
            .flat_map(|(_, range)| range.clone());
        open.extend(delimiters.filter(|at| matches!(bytes[*at], b'*' | b'_' | b'~')));
    }
    open.retain(|at| !escaped(text, *at) && !shielded(at));
    let mut marks: Vec<usize> = html.chain(opened).chain(open).collect();
    marks.retain(|at| *at >= from);
    marks.sort_unstable();
    marks.dedup();
    marks
}

/// `text` with each of `edits`, ranges in order that do not overlap, replaced in one pass.
fn spliced<'a>(text: &str, edits: impl IntoIterator<Item = (Range<usize>, &'a str)>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (range, replacement) in edits {
        out.push_str(&text[copied..range.start]);
        out.push_str(replacement);
        copied = range.end;
    }
    out.push_str(&text[copied..]);
    out
}

/// `text` with every byte [`exposed`] finds backslash-escaped, parsed again to confirm none
/// is left: an escape can leave other delimiters unpaired.
fn escape(mut text: String, from: usize, setting: Setting) -> String {
    loop {
        let marks = exposed(&text, from, setting);
        if marks.is_empty() {
            return text;
        }
        text = spliced(&text, marks.into_iter().map(|at| (at..at, "\\")));
    }
}

/// `text` with every heading rewritten as an ATX heading `level` deeper, its lines joined.
fn demote(text: &str, level: usize) -> String {
    let events = events(text);
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    let mut index = 0;
    while index < events.len() {
        let (Event::Start(Tag::Heading { level: own, .. }), range) = &events[index] else {
            index += 1;
            continue;
        };
        let end = index
            + (events[index..].iter())
                .position(|(event, _)| matches!(event, Event::End(TagEnd::Heading(_))))
                .expect("a heading ends");
        let inner = &events[index + 1..end];
        let marker = "#".repeat((*own as usize + level).min(6));
        let close = range.start + text[range.clone()].trim_end().len();
        match (
            inner.first(),
            inner.iter().map(|(_, inner)| inner.end).max(),
        ) {
            (Some((_, first)), Some(last)) => {
                edits.push((range.start..first.start, format!("{marker} ")));
                for (at, (event, line)) in inner.iter().enumerate() {
                    if matches!(event, Event::SoftBreak | Event::HardBreak) {
                        let next = (inner[at + 1..].iter())
                            .map(|(_, next)| next.start)
                            .find(|start| *start >= line.end)
                            .unwrap_or(line.end);
                        edits.push((line.start..next, " ".to_owned()));
                    }
                }
                edits.push((last..close, String::new()));
            }
            _ => edits.push((range.start..close, marker)),
        }
        index = end + 1;
    }
    spliced(
        text,
        (edits.iter()).map(|(range, replacement)| (range.clone(), replacement.as_str())),
    )
}

/// `text` with a fenced code block it leaves open closed, so nothing after it is code.
fn close(mut text: String) -> String {
    let probe = format!("{text}\n\nx");
    let after = probe.len() - 1;
    let open = (events(&probe).into_iter()).find_map(|(event, range)| match event {
        Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_))) if range.contains(&after) => {
            Some(range.start)
        }
        _ => None,
    });
    if let Some(start) = open {
        let fence = probe[start..].trim_start_matches(' ');
        let mark = fence.chars().next();
        text.push('\n');
        text.extend(fence.chars().take_while(|c| Some(*c) == mark));
    }
    text
}

/// `text` with line ends as line breaks and every other control but a tab as its escape, so it
/// drives no terminal it is printed on.
fn plain(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut shown = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' | '\t' => shown.push(character),
            control if control.is_control() => shown.extend(control.escape_default()),
            character => shown.push(character),
        }
    }
    shown
}

/// Recorded text as blocks below a heading of `level`, ending in one line break.
pub(super) fn block(text: &str, level: usize) -> String {
    let text = plain(text);
    if text.trim_end().is_empty() {
        return String::new();
    }
    // Only line breaks go: the last line may be code, whose trailing whitespace is content.
    let text = text.trim_end_matches('\n');
    let mut text = close(demote(&escape(text.to_owned(), 0, Setting::Blocks), level));
    text.push('\n');
    text
}

/// [`block`] as a quotation.
pub(super) fn quote(text: &str, level: usize) -> String {
    let mut quoted = String::new();
    for line in block(text, level).lines() {
        quoted.push_str(if line.is_empty() { ">" } else { "> " });
        quoted.push_str(line);
        quoted.push('\n');
    }
    quoted
}

/// Recorded text set within a line: its line breaks become spaces, a backtick or emphasis
/// delimiter that pairs with nothing of its own is escaped so it pairs with nothing else in the
/// line either, and a trailing backslash is escaped so it escapes nothing after it.
pub(super) fn line(text: &str) -> String {
    // A leading word keeps the text inline, as it is within the document's line.
    const LEAD: &str = "x ";
    let text = format!("{LEAD}{}", flat(text));
    let mut text = escape(text, LEAD.len(), Setting::Line);
    if escaped(&text, text.len()) {
        text.push('\\');
    }
    text.split_off(LEAD.len())
}

/// `text` as an inline code span on one line, fenced by more backticks than any run inside it.
pub(super) fn code(text: &str) -> String {
    let text = &flat(text);
    let longest = (text.split(|c| c != '`').map(str::len).max()).unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}

/// `text` on one line: each run of line breaks becomes a space.
fn flat(text: &str) -> String {
    let text = plain(text);
    let lines: Vec<&str> = (text.split('\n')).filter(|line| !line.is_empty()).collect();
    lines.join(" ")
}

/// Recorded text as HTML blocks holding nothing but text: raw HTML shows as written, a link or an
/// image as its words and its address, and a heading as a line of its own in bold.
pub(super) fn html(text: &str) -> String {
    let text = plain(text);
    let (mut shown, mut addresses) = (Vec::new(), Vec::new());
    for (event, _) in skyhook_markdown::events(&text) {
        match event {
            Event::Html(markup) | Event::InlineHtml(markup) => shown.push(Event::Text(markup)),
            Event::Start(Tag::HtmlBlock) => shown.push(Event::Start(Tag::Paragraph)),
            Event::End(TagEnd::HtmlBlock) => shown.push(Event::End(TagEnd::Paragraph)),
            Event::Start(Tag::Heading { .. }) => {
                shown.extend([Event::Start(Tag::Paragraph), Event::Start(Tag::Strong)]);
            }
            Event::End(TagEnd::Heading(_)) => {
                shown.extend([Event::End(TagEnd::Strong), Event::End(TagEnd::Paragraph)]);
            }
            Event::Start(
                Tag::Link {
                    link_type,
                    dest_url,
                    ..
                }
                | Tag::Image {
                    link_type,
                    dest_url,
                    ..
                },
            ) => addresses.push((link_type, dest_url)),
            Event::End(TagEnd::Link | TagEnd::Image) => match addresses.pop() {
                None | Some((LinkType::Autolink | LinkType::Email, _)) => {}
                Some((_, address)) => shown.push(Event::Text(format!(" ({address})").into())),
            },
            event => shown.push(event),
        }
    }
    let mut html = String::new();
    pulldown_cmark::html::push_html(&mut html, shown.into_iter());
    html
}

/// Recorded text as it is written, on one line, for an element or an attribute.
pub(super) fn escaped_html(text: &str) -> String {
    escaped_pre(&flat(text))
}

/// Recorded text as it is written, its line breaks kept.
pub(super) fn escaped_pre(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for character in plain(text).chars() {
        match character {
            '&' => shown.push_str("&amp;"),
            '<' => shown.push_str("&lt;"),
            '>' => shown.push_str("&gt;"),
            '"' => shown.push_str("&quot;"),
            '\'' => shown.push_str("&#39;"),
            character => shown.push(character),
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The headings, raw HTML and text of `markdown` as CommonMark parses it, each
    /// emphasis braced.
    fn parsed(markdown: &str) -> (Vec<(usize, String)>, usize, String) {
        let (mut headings, mut html, mut text) = (Vec::new(), 0, String::new());
        let mut heading: Option<(usize, String)> = None;
        for (event, _) in events(markdown) {
            let value = match event {
                Event::Start(Tag::Heading { level, .. }) => {
                    heading = Some((level as usize, String::new()));
                    continue;
                }
                Event::End(TagEnd::Heading(_)) => {
                    headings.extend(heading.take());
                    continue;
                }
                Event::Html(_) | Event::InlineHtml(_) => {
                    html += 1;
                    continue;
                }
                Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough) => "{".into(),
                Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => "}".into(),
                Event::Text(value) | Event::Code(value) => value,
                _ => continue,
            };
            match &mut heading {
                Some((_, title)) => title.push_str(&value),
                None => text.push_str(&value),
            }
        }
        (headings, html, text)
    }

    /// Authored blocks keep their meaning but not their power: headings move below the
    /// page's, raw HTML outside real code shows as written, code stays verbatim to its last
    /// line, and what the page sets after them keeps its own structure.
    #[test]
    fn authored_blocks_never_reshape_the_page() {
        for (authored, headings, text) in [
            (
                "# Cause\r\n<script>x</script> and `<b>`\r\n",
                vec![(3, "Cause".to_owned())],
                "<script>x</script> and `<b>`",
            ),
            (
                "Setext\nheading\n===",
                vec![(3, "Setext heading".into())],
                "",
            ),
            ("> # Quoted", vec![(3, "Quoted".into())], ""),
            // Indented code and fenced code are verbatim, an unfinished fence closed.
            ("text\n\n    # kept <i>  \n\n", vec![], "text# kept <i>  \n"),
            ("```\n# kept <i> \t\n", vec![], "# kept <i> \t\n"),
            ("~~~~\n~~~\n<i>", vec![], "~~~\n<i>\n"),
            // A backtick that forms no code span shields nothing.
            ("`open <b>", vec![], "`open <b>"),
            ("\\`<b>`", vec![], "`<b>`"),
            // Raw HTML shows exactly as written, a backtick it holds pairing with nothing.
            ("<b title='`'> `<i>`", vec![], "<b title='`'> <i>"),
        ] {
            let page = format!("## Section\n\n{}\n## After\n\nfact\n", block(authored, 2));
            let (found, html, rendered) = parsed(&page);
            let mut expected = vec![(2, "Section".to_owned())];
            expected.extend(headings);
            expected.push((2, "After".to_owned()));
            assert_eq!(found, expected, "{authored:?}: {page}");
            assert_eq!(html, 0, "{authored:?}: {page}");
            assert_eq!(rendered, format!("{text}fact"), "{authored:?}: {page}");
        }
    }

    /// Text within a line pairs no backtick or emphasis delimiter with the page's code or
    /// with other authored text in its paragraph, keeps the code and emphasis it closes
    /// itself, and its line breaks never start a block.
    #[test]
    fn authored_lines_stay_within_their_line() {
        for (authored, text) in [
            ("a `b` <c>", "a b <c>"),
            ("unpaired `tick", "unpaired `tick"),
            ("two\n```\nlines", "two ``` lines"),
            ("a*b and x_ _y, a~~b", "a*b and x_ _y, a~~b"),
            ("**own** _own_ ~~own~~ ***a*", "{own} {own} {own} **{a}"),
            ("<http://a_b*c>", "<http://a_b*c>"),
            ("<b title='`*'> `<i>`", "<b title='`*'> <i>"),
        ] {
            let page = format!(
                "Root flaw 1: {}. Candidate `2`: {} (x).\n",
                line(authored),
                line(authored)
            );
            let (headings, html, rendered) = parsed(&page);
            assert!(headings.is_empty(), "{page}");
            assert_eq!(
                (html, rendered),
                (0, format!("Root flaw 1: {text}. Candidate 2: {text} (x).")),
                "{page}"
            );
        }
    }

    /// Nothing recorded links, loads or defines anything, in blocks or within a line, and it
    /// shows as written; code keeps its brackets, and a control shows as its escape.
    #[test]
    fn recorded_text_holds_no_link() {
        for (recorded, text) in [
            ("[x](javascript:y)", "[x](javascript:y)"),
            ("![i](http://t/i.png)", "![i](http://t/i.png)"),
            ("a ] b [", "a ] b ["),
            ("[7]: http://t/x", "[7]: http://t/x"),
            ("<javascript:y> and `[a](b)`", "<javascript:y> and [a](b)"),
            ("`a \\", "`a \\"),
            ("\u{1b}[2J", "\\u{1b}[2J"),
        ] {
            for set in [block(recorded, 1), format!("{} (x)\n", line(recorded))] {
                let document = format!("See [7].\n\n{set}\n[7]\n");
                let mut rendered = String::new();
                for (event, _) in events(&document) {
                    match event {
                        Event::Start(Tag::Link { .. } | Tag::Image { .. }) => {
                            panic!("{recorded:?} leads somewhere: {document}")
                        }
                        Event::Text(value) | Event::Code(value) => rendered.push_str(&value),
                        _ => {}
                    }
                }
                let rendered = rendered.replace(" (x)", "");
                assert_eq!(rendered, format!("See [7].{text}[7]"), "{document}");
            }
        }
        let shown =
            html("<script>x</script>\n\n[a](javascript:y) ![i](http://t/i) `<b>` <javascript:z>");
        let expected = "<p>&lt;script&gt;x&lt;/script&gt;\n</p>\n<p>a (javascript:y) i (http://t/i) \
                        <code>&lt;b&gt;</code> javascript:z</p>\n";
        assert_eq!(shown, expected);
        let fenced = block("```\n[a](b)\n```", 1);
        assert_eq!(fenced, "```\n[a](b)\n```\n");
    }

    #[test]
    fn code_spans_outrun_the_backticks_they_hold() {
        assert_eq!(code("a `b`"), "`` a `b` ``");
    }
}
