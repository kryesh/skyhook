//! Standalone Markdown titles that split prose into sections.
use super::events;
use pulldown_cmark::{Event, RefDefs, Tag, TagEnd};
use std::ops::Range;
use std::sync::Arc;

pub struct Section<'a> {
    /// The title line that opens the section.
    pub title: Option<Source<'a>>,
    pub body: Source<'a>,
    // The standalone rendering, only when it also gives the displayed title.
    line: Option<String>,
}

/// Part of a text and the text's link definitions from outside that part, so
/// its references resolve as they did in the whole text. Definitions lead, where
/// an unclosed fence in the part cannot swallow them.
pub struct Source<'a> {
    pub text: &'a str,
    pub definitions: Arc<String>,
}

impl Source<'_> {
    pub fn markdown(&self) -> String {
        [self.definitions.as_str(), self.text].concat()
    }
}

impl Section<'_> {
    /// Its title as the one line of plain text it renders as, where it has one: what a
    /// folded summary of the sections names it by.
    pub fn title_text(&self) -> Option<String> {
        self.line
            .clone()
            .or_else(|| title_text(events(&self.title.as_ref()?.markdown())))
    }
}

/// In source order the definitions within a part occupy a single range of
/// the prefix. Most parts exclude nothing and share the whole prefix.
struct Definitions {
    prefix: Arc<String>,
    // Start of each definition in the document and in the prefix.
    offsets: Vec<(usize, usize)>,
    multiline: bool,
}

impl Definitions {
    fn new(text: &str, definitions: &RefDefs<'_>) -> Self {
        let mut spans: Vec<_> = definitions
            .iter()
            .map(|(_, definition)| definition.span.clone())
            .collect();
        spans.sort_unstable_by_key(|span| span.start);
        let mut prefix = String::new();
        let mut multiline = false;
        let offsets = spans
            .into_iter()
            .map(|span| {
                let offset = (span.start, prefix.len());
                let definition = &text[span];
                multiline |= definition.contains(['\r', '\n']);
                prefix.push_str(definition);
                prefix.push_str("\n\n");
                offset
            })
            .collect();
        Self {
            prefix: Arc::new(prefix),
            offsets,
            multiline,
        }
    }

    fn outside(&self, part: &Range<usize>) -> Arc<String> {
        let offset = |byte| {
            let index = self.offsets.partition_point(|&(start, _)| start < byte);
            self.offsets
                .get(index)
                .map_or(self.prefix.len(), |&(_, offset)| offset)
        };
        let (from, to) = (offset(part.start), offset(part.end));
        if from == to {
            self.prefix.clone()
        } else {
            Arc::new([&self.prefix[..from], &self.prefix[to..]].concat())
        }
    }
}

/// Splits `text` at its titles: top-level headings or wholly bold/italic
/// paragraphs rendering as one line and followed by a blank line. Until that blank
/// line arrives, a streaming title may still continue its paragraph.
pub fn sections(text: &str) -> Vec<Section<'_>> {
    let parsed = events(text);
    let definitions = Definitions::new(text, parsed.reference_definitions());
    let source = |part: Range<usize>| Source {
        definitions: definitions.outside(&part),
        text: text[part].trim_matches(['\r', '\n']),
    };
    let blank_after = |start: usize| {
        let next = text[start..].split_inclusive('\n').nth(1);
        next.is_some_and(|next| next.ends_with('\n') && next.trim().is_empty())
    };
    let mut sections = Vec::new();
    let mut push = |title: Option<Range<usize>>, line, body| {
        let title = title.map(source);
        let body = source(body);
        if title.is_some() || !body.text.is_empty() {
            sections.push(Section { title, body, line });
        }
    };
    // The body runs from `start` to the end of its last rendered block, so
    // link definitions alone leave it empty.
    let (mut title, mut line) = (None, None);
    let (mut start, mut end, mut depth) = (0, 0, 0usize);
    let mut blocks = parsed.peekable();
    while let Some((event, range)) = blocks.next() {
        match event {
            Event::Start(tag) => {
                let shaped = depth == 0
                    && match tag {
                        Tag::Heading { .. } => true,
                        Tag::Paragraph => matches!(
                            blocks.peek(),
                            Some((Event::Start(Tag::Strong | Tag::Emphasis), inner))
                                if text[inner.clone()] == *text[range.clone()].trim()
                        ),
                        _ => false,
                    };
                if !shaped || !blank_after(range.start) {
                    depth += 1;
                    continue;
                }
                let inline = blocks.by_ref().take_while(|(event, _)| {
                    !matches!(event, Event::End(TagEnd::Heading(_) | TagEnd::Paragraph))
                });
                // A title must stand alone even before a later definition resolves a link.
                let raw = &text[range.clone()];
                let references = !definitions.prefix.is_empty() && raw.contains('[');
                let rendered = if references {
                    inline.for_each(drop);
                    title_text(events(raw))
                } else {
                    title_text(inline)
                };
                if let Some(rendered) = rendered {
                    push(title, line, start..end);
                    (start, end) = (range.end, range.end);
                    title = Some(range);
                    // A multiline definition can carry container markup that
                    // renders when prefixed to a title outside the container.
                    line = (!references && !definitions.multiline).then_some(rendered);
                } else {
                    end = range.end;
                }
            }
            Event::End(_) => {
                depth -= 1;
                if depth == 0 {
                    end = range.end;
                }
            }
            // The one top-level block without start and end events.
            Event::Rule => end = range.end,
            _ => {}
        }
    }
    push(title, line, start..end);
    sections
}

/// The one line of visible text a title's `source` renders as: a break or a newline in
/// its text starts another line, and a link shows its destination after its text unless
/// that text is the destination already.
fn title_text<'a>(inline: impl Iterator<Item = (Event<'a>, Range<usize>)>) -> Option<String> {
    let mut line = String::new();
    let mut links = Vec::new();
    // A break ends a line even if empty; the last line counts only if it has
    // a span. Remember the last span's start to compare it with a link target.
    let mut breaks = 0;
    let mut last = None;
    for (event, _) in inline {
        match event {
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                for (index, part) in text.split('\n').enumerate() {
                    if index > 0 {
                        breaks += 1;
                        last = None;
                    }
                    if !part.is_empty() {
                        last = Some(line.len());
                        line.push_str(part);
                    }
                }
            }
            Event::Code(code) => {
                last = Some(line.len());
                line.push_str(&code);
            }
            Event::SoftBreak | Event::HardBreak => {
                breaks += 1;
                last = None;
            }
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                links.push(dest_url);
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                if let Some(url) = links.pop()
                    && !url.is_empty()
                    && last.is_none_or(|start| line[start..] != *url)
                {
                    last = Some(line.len());
                    line.push_str(" (");
                    line.push_str(&url);
                    line.push(')');
                }
            }
            _ => {}
        }
    }
    (breaks + usize::from(last.is_some()) == 1 && !line.trim().is_empty()).then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_are_standalone_top_level_emphasis_or_headings() {
        let body = "Body **not** a title.\n```\n# comment\n```\n- **item**\n\n**a** and **b**";
        let text = format!("Intro\n\n**First**\n\n{body}\n\n## Second\n\n*Third `x`*\r\n\r\ntail");
        let split: Vec<_> = sections(&text)
            .into_iter()
            .map(|section| (section.title.map(|title| title.text), section.body.text))
            .collect();
        assert_eq!(
            split,
            [
                (None, "Intro"),
                (Some("**First**"), body),
                (Some("## Second"), ""),
                (Some("*Third `x`*"), "tail"),
            ]
        );
        let title = sections("## [prefix **url**](url) [![alt](img)](link) `x`&#10;\n\nbody");
        assert_eq!(
            title[0].title_text().as_deref(),
            Some("prefix url alt (img) (link) x")
        );
        let untitled = [
            "Setext\n---\n\n**open",
            "Intro\n\n**Streaming**\n",
            "**Bold**\nnext line",
            "## Heading\nnext line\n\nmore",
            "**One&#10;Two**\n\nbody",
            "#\n\nbody",
            "**&nbsp;**\n\nbody",
        ];
        for text in untitled {
            let untitled = sections(text);
            assert!(
                untitled.len() == 1 && untitled[0].title.is_none(),
                "{text:?}"
            );
        }
    }

    #[test]
    fn titles_split_in_isolation_but_display_with_their_definitions() {
        // Resolving the link hides the line break in the reference label.
        let text = "## [link][a&#10;b]\n\nbody\n\n[a&#10;b]: /example";
        assert!(sections(text)[0].title.is_none());
        // An empty link still opens a section, but has no visible title.
        let text = "## [][ref]\n\nbody\n\n[ref]: <>";
        let section = sections(text).pop().unwrap();
        assert!(section.title.is_some());
        assert_eq!(section.title_text(), None);
        // The quoted continuation renders separately outside its blockquote.
        let text = "## Plain\n\n> [ref]: /link\n> \"title\"\n";
        assert_eq!(
            sections(text)[0].title_text().as_deref(),
            Some("\"title\"Plain")
        );
    }

    #[test]
    fn references_resolve_against_definitions_in_other_sections() {
        let definition = "[ref]: https://example.com";
        let text = format!(
            "**See [docs][ref]**\n\nBody\n\n## Next\n\nMore [docs][ref]\n\n{definition}\n\nEnd"
        );
        let definition = format!("{definition}\n\n");
        let definition = definition.as_str();
        let [first, next] = sections(&text).try_into().ok().unwrap();
        assert_eq!(
            first.title_text().as_deref(),
            Some("See docs (https://example.com)")
        );
        let heading = first.title.unwrap();
        assert_eq!(heading.definitions.as_str(), definition);
        assert_eq!(first.body.definitions.as_str(), definition);
        // A definition within a part is not repeated.
        assert!(next.body.definitions.is_empty());
        let text = "[a]: /a\n\n## Heading\n\nbody\n\n[b]: /b\n\nend\n\n## Tail\n\n[c]: /c";
        assert_eq!(
            sections(text)[0].body.markdown(),
            "[a]: /a\n\n[c]: /c\n\nbody\n\n[b]: /b\n\nend"
        );
        // A body of definitions alone renders nothing, so it is empty.
        let only = sections("## Only\n\n[ref]: https://example.com");
        assert!(only.len() == 1 && only[0].body.text.is_empty());
        // An unclosed fence in a streaming part cannot swallow definitions.
        let text = "Intro [x][ref]\n\n[ref]: https://example.com\n\n## Code\n\n```\nlet x;";
        let body = sections(text).pop().unwrap().body.markdown();
        let shown = events(&body).filter_map(|(event, _)| match event {
            Event::Text(text) => Some(text.into_string()),
            _ => None,
        });
        assert!(!shown.collect::<String>().contains("[ref]"));
    }
}
