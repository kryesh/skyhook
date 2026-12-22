//! Markdown event interpretation, styles, and source container metadata.
use super::SourceSpan;
use super::tables::{Table, TableLine};
use crate::tui::theme::theme;
use crate::tui::tool_view::{self, Document, Section};
use pulldown_cmark::{CodeBlockKind, Event, Tag, TagEnd};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use skyhook_markdown::{Prose, events};
use std::ops::Range;

#[derive(Default)]
pub(super) struct LineInfo {
    pub(super) prefix_spans: usize,
    pub(super) continuation: Line<'static>,
    pub(super) code: Option<usize>,
    /// The source position of the first event since the previous line, or
    /// that line's own origin: independent of width, unlike line counts.
    pub(super) origin: usize,
    /// A table line's cell fragments, which identify its source instead.
    pub(super) cells: Option<Vec<SourceSpan>>,
}

/// A rendered logical line travels with the metadata that describes it.
#[derive(Default)]
pub(super) struct ParsedLine {
    pub(super) line: Line<'static>,
    pub(super) info: LineInfo,
}

impl From<Line<'static>> for ParsedLine {
    fn from(line: Line<'static>) -> Self {
        Self {
            line,
            info: LineInfo::default(),
        }
    }
}

pub(super) struct Parsed {
    pub(super) lines: Vec<ParsedLine>,
    /// Closed, named fences: the sources the highlight cache may color.
    pub(super) fences: Document,
    pub(super) prefix: super::Prefix,
}

/// Pulldown emits an end event even for an unfinished fence. Its source range
/// includes a real closing marker, but text events consume invalid candidates.
/// Track the un-emitted tail so EOF/container closure cannot enable highlighting.
struct Fence {
    marker: u8,
    tail: Range<usize>,
}

impl Fence {
    fn new(text: &str, range: Range<usize>) -> Self {
        let body = text[range.clone()]
            .find('\n')
            .map_or(range.end, |end| range.start + end + 1);
        Self {
            marker: text.as_bytes()[range.start],
            tail: body..range.end,
        }
    }

    fn text(&mut self, end: usize) {
        self.tail.start = end;
    }

    fn closed(self, text: &str) -> bool {
        text.as_bytes()[self.tail].contains(&self.marker)
    }
}

#[derive(Default)]
struct List {
    next: Option<u64>,
    indent: usize,
    task_indent: usize,
    loose: bool,
    started: bool,
}

enum Container {
    Quote,
    List(List),
}

enum CodeSource {
    Literal,
    Named {
        language: String,
        source: String,
        fence: Fence,
    },
}

struct ActiveCodeBlock {
    id: usize,
    rows: usize,
    source: CodeSource,
}

struct Renderer<'a> {
    input: &'a str,
    width: usize,
    lines: Vec<ParsedLine>,
    marker_spans: usize,
    next_code_id: usize,
    spans: Vec<Span<'static>>,
    gap: bool,
    resumed: bool,
    heading: usize,
    bold: usize,
    italic: usize,
    strike: usize,
    code: Option<ActiveCodeBlock>,
    highlights: Option<&'a tool_view::HighlightCache>,
    containers: Vec<Container>,
    marker_only: bool,
    links: Vec<String>,
    table: Option<Table>,
    fences: Document,
    /// The cell fragments of the table line being flushed.
    cells: Option<Vec<SourceSpan>>,
    /// The origin of the next line, once an event has arrived for it.
    origin: Option<usize>,
    last_origin: usize,
}

impl Renderer<'_> {
    fn origin(&mut self) -> usize {
        self.last_origin = self.origin.take().unwrap_or(self.last_origin);
        self.last_origin
    }

    fn list(&self) -> Option<&List> {
        self.containers
            .iter()
            .rev()
            .find_map(|container| match container {
                Container::List(list) => Some(list),
                Container::Quote => None,
            })
    }

    fn list_mut(&mut self) -> Option<&mut List> {
        self.containers
            .iter_mut()
            .rev()
            .find_map(|container| match container {
                Container::List(list) => Some(list),
                Container::Quote => None,
            })
    }

    fn style(&self) -> Style {
        let content = &theme().ui;
        // Foreground precedence is independent of modifiers: code/link wins
        // over headings (including table headers), then strong, then prose.
        // Prose keeps its row's surface colour, so reasoning stays muted.
        let foreground = if self.code.is_some() {
            Some(content.emphasis)
        } else if !self.links.is_empty() {
            Some(content.accent)
        } else if self.heading > 0 {
            Some(content.emphasis)
        } else if self.bold > 0 {
            Some(content.strong)
        } else if self
            .containers
            .iter()
            .any(|c| matches!(c, Container::Quote))
        {
            Some(content.muted)
        } else {
            None
        };
        let mut style = Style {
            fg: foreground,
            ..Style::default()
        };
        if self.bold > 0 || self.heading > 0 {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.italic > 0 {
            style = style.add_modifier(Modifier::ITALIC);
        }
        if self.strike > 0 {
            style = style.add_modifier(Modifier::CROSSED_OUT);
        }
        if !self.links.is_empty() {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        style
    }

    fn begin(&mut self) {
        if self.gap && (self.resumed || !self.lines.is_empty()) {
            let origin = self.origin();
            self.lines.push(ParsedLine {
                info: LineInfo {
                    origin,
                    ..LineInfo::default()
                },
                ..ParsedLine::default()
            });
        }
        self.gap = false;
    }

    /// The hanging prefix of a line's continuation rows inside the containers.
    fn continuation(&self) -> Line<'static> {
        let mut continuation = Vec::new();
        for (depth, container) in self.containers.iter().enumerate() {
            match container {
                Container::Quote => {
                    continuation.push(Span::styled("│ ", Style::default().fg(theme().ui.muted)))
                }
                Container::List(list) => {
                    // The checkbox hangs only the task's own paragraph. A
                    // descendant list/quote starts at the ordinary item indent,
                    // so its continuation must not inherit ancestor checkboxes.
                    let task_indent = if depth + 1 == self.containers.len() {
                        list.task_indent
                    } else {
                        0
                    };
                    continuation.push(Span::raw(" ".repeat(list.indent + task_indent)));
                }
            }
        }
        Line::from(continuation)
    }

    /// Push the pending spans as a line. `force` pushes one with none: a line
    /// whose source shows nothing, unlike a blank separator, keeps its row.
    fn flush(&mut self, force: bool) {
        let cells = self.cells.take();
        if !force && self.spans.is_empty() {
            return;
        }
        self.begin();
        let mut spans = Vec::new();
        for container in &self.containers {
            match container {
                Container::Quote => {
                    spans.push(Span::styled("│ ", Style::default().fg(theme().ui.muted)))
                }
                Container::List(list) => {
                    let indent = list.indent;
                    if indent > 0 {
                        spans.push(Span::raw(" ".repeat(indent)));
                    }
                }
            }
        }
        let prefix_spans = spans.len() + self.marker_spans;
        let shift: usize = spans.iter().map(|span| span.content.len()).sum();
        let cells = cells.map(|cells| {
            let shifted = cells.into_iter().map(|cell| SourceSpan {
                shown: cell.shown.start + shift..cell.shown.end + shift,
                ..cell
            });
            shifted.collect()
        });
        spans.append(&mut self.spans);
        self.marker_spans = 0;
        self.marker_only = false;
        if let Some(list) = self.list_mut()
            && list.indent == 0
        {
            list.indent = list
                .next
                .map_or(2, |next| format!("{}. ", next.saturating_sub(1)).len());
        }
        let continuation = self.continuation();
        let origin = self.origin();
        self.lines.push(ParsedLine {
            line: Line::from(spans),
            info: LineInfo {
                prefix_spans,
                continuation,
                code: self.code.as_ref().map(|code| code.id),
                origin,
                cells,
            },
        });
        if let Some(code) = &mut self.code {
            code.rows += 1;
        }
    }

    fn block_end(&mut self) {
        self.flush(false);
        self.gap = true;
    }

    fn text(&mut self, text: &str, style: Style) {
        if !text.is_empty() {
            self.marker_only = false;
        }
        for (index, part) in text.split('\n').enumerate() {
            if index > 0 {
                self.flush(true);
            }
            if !part.is_empty() {
                self.spans.push(Span::styled(part.to_owned(), style));
            }
        }
    }

    fn event(&mut self, event: Event<'_>, range: Range<usize>) {
        self.origin.get_or_insert(range.start);
        match event {
            Event::Start(Tag::Strong) => self.bold += 1,
            Event::Start(Tag::Heading { .. }) => {
                if !self.marker_only {
                    self.flush(false);
                }
                self.heading += 1;
            }
            Event::End(TagEnd::Strong) => self.bold = self.bold.saturating_sub(1),
            Event::End(TagEnd::Heading(_)) => {
                self.heading = self.heading.saturating_sub(1);
                self.block_end();
            }
            Event::Start(Tag::Emphasis) => self.italic += 1,
            Event::End(TagEnd::Emphasis) => self.italic = self.italic.saturating_sub(1),
            Event::Start(Tag::Strikethrough) => self.strike += 1,
            Event::End(TagEnd::Strikethrough) => self.strike = self.strike.saturating_sub(1),
            Event::Start(Tag::CodeBlock(kind)) => {
                if !self.marker_only {
                    self.flush(false);
                }
                self.next_code_id += 1;
                let source = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace()
                            .next()
                            .map_or(CodeSource::Literal, |language| CodeSource::Named {
                                language: language.to_owned(),
                                source: String::new(),
                                fence: Fence::new(self.input, range),
                            })
                    }
                    CodeBlockKind::Indented => CodeSource::Literal,
                };
                self.code = Some(ActiveCodeBlock {
                    id: self.next_code_id,
                    rows: 0,
                    source,
                });
            }
            Event::End(TagEnd::CodeBlock) => {
                let code = self.code.as_mut().expect("end inside code block");
                if let CodeSource::Named {
                    language,
                    source,
                    fence,
                } = std::mem::replace(&mut code.source, CodeSource::Literal)
                    && !source.is_empty()
                {
                    let role = tool_view::Role::Constant;
                    if fence.closed(self.input) {
                        let document = Document {
                            sections: vec![Section::Code {
                                source: source.as_str().into(),
                                language,
                                indent: 0,
                                gutters: Default::default(),
                                role,
                            }],
                        };
                        let mut lines = document.lines(self.highlights);
                        self.fences.sections.extend(document.sections);
                        if source.ends_with('\n') {
                            lines.pop();
                        }
                        for line in lines {
                            self.spans.extend(line.spans);
                            self.flush(true);
                        }
                    } else {
                        // Nothing can highlight an unfinished fence. Don't copy
                        // and hash it as a document whose key would be discarded.
                        let source = crate::tui::format::Clean::from(source);
                        let style = Style::default().fg(role.color());
                        for line in source.split_terminator('\n') {
                            self.spans.push(Span::styled(line.to_owned(), style));
                            self.flush(true);
                        }
                    }
                }
                if self.code.as_ref().unwrap().rows == 0 && self.spans.is_empty() {
                    self.flush(true);
                }
                self.block_end();
                self.code = None;
            }
            Event::Start(Tag::BlockQuote(_)) => {
                self.flush(false);
                self.containers.push(Container::Quote);
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                self.block_end();
                self.containers.pop();
            }
            Event::Start(Tag::List(next)) => {
                self.flush(false);
                // Nested lists attach directly to their parent item.
                if self.list().is_some() {
                    self.gap = false;
                }
                self.containers.push(Container::List(List {
                    next,
                    indent: 0,
                    task_indent: 0,
                    loose: false,
                    started: false,
                }));
            }
            Event::End(TagEnd::List(_)) => {
                self.flush(false);
                self.containers.pop();
                self.gap = true;
            }
            Event::Start(Tag::Item) => {
                if self.list().is_some_and(|list| list.started && !list.loose) {
                    self.gap = false;
                }
                self.begin();
                self.marker_only = true;
                let list = self.list_mut().expect("item inside list");
                list.indent = 0;
                list.task_indent = 0;
                list.started = true;
                let marker = if let Some(next) = &mut list.next {
                    let marker = format!("{next}. ");
                    *next = next.saturating_add(1);
                    marker
                } else {
                    "• ".to_owned()
                };
                self.spans.push(Span::styled(
                    marker,
                    Style::default().fg(theme().ui.emphasis),
                ));
                self.marker_spans = self.spans.len();
            }
            Event::End(TagEnd::Item) => self.flush(false),
            Event::Start(Tag::Paragraph) => {
                if matches!(self.containers.last(), Some(Container::List(_))) {
                    self.list_mut().unwrap().loose = true;
                }
                // A loose item's first paragraph follows its marker on the same row.
                if self.spans.is_empty() {
                    self.begin();
                }
            }
            Event::End(TagEnd::Paragraph) => self.block_end(),
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                self.links.push(dest_url.into_string());
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                let style = self.style();
                // Autolinks already show the destination.
                if let Some(url) = self.links.pop()
                    && !url.is_empty()
                    && !self.spans.last().is_some_and(|span| span.content == url)
                {
                    self.spans.push(Span::styled(format!(" ({url})"), style));
                }
            }
            Event::Text(value) | Event::Html(value) | Event::InlineHtml(value) => {
                let overflow = self.code.as_ref().is_some_and(|code| match &code.source {
                    CodeSource::Named { source, .. } => {
                        value.len() > tool_view::MAX_SECTION.saturating_sub(source.len())
                    }
                    CodeSource::Literal => false,
                });
                if overflow {
                    // Oversized fences stay on the original streaming text
                    // path, without allocating/hashing a second huge source.
                    let code = self.code.as_mut().unwrap();
                    if let CodeSource::Named { source, .. } =
                        std::mem::replace(&mut code.source, CodeSource::Literal)
                    {
                        self.text(&source, self.style());
                    }
                }
                if let Some(ActiveCodeBlock {
                    source: CodeSource::Named { source, fence, .. },
                    ..
                }) = &mut self.code
                {
                    source.push_str(&value);
                    fence.text(range.end);
                } else {
                    self.text(&value, self.style());
                }
            }
            Event::Code(value) => {
                self.marker_only = false;
                self.spans.push(Span::styled(
                    value.into_string(),
                    self.style().fg(theme().ui.emphasis),
                ));
            }
            Event::SoftBreak | Event::HardBreak => self.flush(true),
            Event::Rule => {
                self.flush(false);
                self.spans.push(Span::raw("—"));
                self.block_end();
            }
            Event::TaskListMarker(checked) => {
                self.spans.push(Span::styled(
                    if checked { "[x] " } else { "[ ] " },
                    Style::default().fg(theme().ui.emphasis),
                ));
                self.marker_spans += 1;
                if let Some(list) = self.list_mut() {
                    list.task_indent = 4;
                }
            }
            Event::Start(Tag::Table(alignments)) => {
                self.flush(false);
                self.table = Some(Table::new(alignments));
            }
            Event::End(TagEnd::TableCell) => {
                let cell = Line::from(std::mem::take(&mut self.spans));
                self.table.as_mut().unwrap().push_cell(cell, range.start);
            }
            Event::Start(Tag::TableHead) => self.heading += 1,
            Event::End(TagEnd::TableHead) => {
                self.heading = self.heading.saturating_sub(1);
                self.table.as_mut().unwrap().finish_row()
            }
            Event::End(TagEnd::TableRow) => self.table.as_mut().unwrap().finish_row(),
            Event::End(TagEnd::Table) => {
                // The rows hang inside the containers as continuations do,
                // so layout never wraps them again.
                let width = self
                    .width
                    .saturating_sub(self.continuation().width())
                    .max(1);
                for TableLine { line, cells } in self.table.take().unwrap().lines(width) {
                    // A cell fragment shows source even with no visible text;
                    // a blank borderless separator shows none.
                    let source = !cells.is_empty();
                    self.spans = line.spans;
                    self.cells = Some(cells);
                    self.flush(source);
                }
                self.gap = true;
            }
            _ => {}
        }
    }
}

pub(super) fn parse(
    text: &str,
    placeholder: bool,
    width: usize,
    cache: Option<&tool_view::HighlightCache>,
) -> Parsed {
    parse_from(text, placeholder, width, cache, 0)
}

pub(super) fn parse_from(
    text: &str,
    placeholder: bool,
    width: usize,
    cache: Option<&tool_view::HighlightCache>,
    start: usize,
) -> Parsed {
    let mut renderer = Renderer {
        input: text,
        width,
        lines: Vec::new(),
        marker_spans: 0,
        next_code_id: 0,
        spans: Vec::new(),
        gap: start != 0,
        resumed: start != 0,
        heading: 0,
        bold: 0,
        italic: 0,
        strike: 0,
        code: None,
        highlights: cache,
        containers: Vec::new(),
        marker_only: false,
        links: Vec::new(),
        table: None,
        fences: Document::default(),
        cells: None,
        origin: None,
        last_origin: 0,
    };
    let mut prose = Prose::default();
    let suffix = &text[start..];
    let mut prefix = super::Prefix {
        through: start,
        rows: 0,
    };
    let mut depth = 0usize;
    for (event, range) in events(suffix) {
        let top = match &event {
            Event::Start(_) => {
                depth += 1;
                None
            }
            Event::End(tag) => {
                depth -= 1;
                (depth == 0).then_some(*tag)
            }
            _ => None,
        };
        renderer.event(event, start + range.start..start + range.end);
        // An empty heading, for instance, can leave an origin pending for
        // the next row. Only resume after consuming that origin.
        if let Some(tag) = top
            && let Some(end) = prose.end(suffix, tag, &range)
            && renderer.origin.is_none()
            && !renderer.lines.is_empty()
        {
            prefix = super::Prefix {
                through: start + end,
                rows: renderer.lines.len(),
            };
        }
    }
    renderer.flush(false);
    if placeholder && start == 0 && renderer.lines.is_empty() {
        renderer.lines.push(ParsedLine::default());
    }
    Parsed {
        lines: renderer.lines,
        fences: renderer.fences,
        prefix,
    }
}

/// A title's styled line: the one line of visible text `source` renders as.
pub(crate) fn title(source: &str) -> Option<Line<'static>> {
    let [parsed] = <[_; 1]>::try_from(parse(source, false, usize::MAX, None).lines).ok()?;
    (!parsed.line.to_string().trim().is_empty()).then_some(parsed.line)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ratatui::style::Color;

    pub(crate) fn render(text: &str, placeholder: bool, width: usize) -> Vec<Line<'static>> {
        render_highlighted(text, placeholder, width, None)
    }

    pub(crate) fn render_highlighted(
        text: &str,
        placeholder: bool,
        width: usize,
        cache: Option<&tool_view::HighlightCache>,
    ) -> Vec<Line<'static>> {
        let lines = parse(text, placeholder, width, cache).lines;
        lines.into_iter().map(|parsed| parsed.line).collect()
    }

    pub(crate) fn rendered(text: &str, width: usize) -> Vec<Line<'static>> {
        render(text, false, width)
    }

    pub(crate) fn strings(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    }

    fn span_style(lines: &[Line<'_>], text: &str) -> Style {
        let mut spans = lines.iter().flat_map(|line| &line.spans);
        let span = spans.find(|span| span.content == text);
        span.unwrap_or_else(|| panic!("missing span {text:?} in {:?}", strings(lines)))
            .style
    }

    /// Assert a span's foreground and that it carries at least `modifiers`.
    fn assert_style(lines: &[Line<'_>], text: &str, fg: Color, modifiers: Modifier) {
        let style = span_style(lines, text);
        assert_eq!(style.fg, Some(fg), "{text}");
        assert!(style.add_modifier.contains(modifiers), "{text}: {style:?}");
    }

    #[test]
    fn empty_and_multiple_code_blocks_keep_distinct_ids() {
        let source = "```rust\n```\n\nprose\n\n```\n\n```\n\n    indented\n\n```rust\nlast\n```";
        let parsed = parse(source, false, 80, None);
        let lines: Vec<_> = parsed
            .lines
            .iter()
            .map(|parsed| (parsed.info.code, parsed.line.to_string()))
            .collect();
        let code: Vec<_> = lines
            .iter()
            .filter_map(|(id, text)| id.map(|id| (id, text.as_str())))
            .collect();
        assert_eq!(code, [(1, ""), (2, ""), (3, "indented"), (4, "last")]);
        let mut prose = lines.iter().filter(|(_, text)| text == "prose");
        assert!(prose.all(|(id, _)| id.is_none()));
    }

    #[test]
    fn nested_foregrounds_preserve_heading_and_inline_modifiers() {
        let lines = rendered(
            "# head **strong** *italic* [link](https://example.com) **[*`code`*](https://code.example)**\n\n**bold *emphasis* [linked](https://strong.example) `inline`**\n\n*neutral* plain",
            200,
        );
        let (bold, italic, underlined) = (Modifier::BOLD, Modifier::ITALIC, Modifier::UNDERLINED);
        let content = &theme().ui;
        for (text, fg, modifiers) in [
            ("strong", content.emphasis, bold),
            ("italic", content.emphasis, bold | italic),
            ("link", content.accent, bold | underlined),
            (" (https://example.com)", content.accent, bold | underlined),
            ("linked", content.accent, bold | underlined),
            (
                " (https://strong.example)",
                content.accent,
                bold | underlined,
            ),
            ("code", content.emphasis, bold | italic | underlined),
            ("emphasis", content.strong, bold | italic),
            ("inline", content.emphasis, bold),
        ] {
            assert_style(&lines, text, fg, modifiers);
        }
        let neutral = span_style(&lines, "neutral");
        assert_eq!((neutral.fg, neutral.add_modifier), (None, italic));
    }

    #[test]
    fn quote_and_list_markers_use_content_roles_without_changing_text() {
        let lines = rendered(
            "> quoted *quiet*\n\n- bullet\n- [x] done\n\n3. numbered",
            80,
        );
        let expected = [
            "│ quoted quiet",
            "",
            "• bullet",
            "• [x] done",
            "",
            "3. numbered",
        ];
        assert_eq!(strings(&lines), expected);
        // Prose leaves its colour to the row's surface.
        for (text, fg) in [
            ("│ ", Some(theme().ui.muted)),
            ("quoted ", Some(theme().ui.muted)),
            ("• ", Some(theme().ui.emphasis)),
            ("[x] ", Some(theme().ui.emphasis)),
            ("3. ", Some(theme().ui.emphasis)),
            ("bullet", None),
        ] {
            assert_eq!(span_style(&lines, text).fg, fg, "{text}");
        }
        let quiet = span_style(&lines, "quiet");
        assert_eq!(
            (quiet.fg, quiet.add_modifier),
            (Some(theme().ui.muted), Modifier::ITALIC)
        );
    }

    #[test]
    fn fenced_code_fallback_preserves_rows_whitespace_and_container_prefixes() {
        for body in ["", "\n", "one\n", "one  \n\n", "one\n\ntwo  \n"] {
            let plain = format!("before\n\n```\n{body}```\n\nafter");
            let labelled = plain.replacen("```\n", "```rust extra-info\n", 1);
            for prefix in ["", "> "] {
                let quote = |source: &str| {
                    let lines = source.lines().map(|line| format!("{prefix}{line}"));
                    strings(&rendered(&lines.collect::<Vec<_>>().join("\n"), 80))
                };
                assert_eq!(quote(&labelled), quote(&plain));
            }
        }
        let lines = rendered("- ```rust\n  let x = 1;  \n\n  ```", 80);
        assert_eq!(strings(&lines), ["• let x = 1;  ", "  "]);
        // A named fence falls back to plain text with the code role.
        let body = format!("small\n{}  \n\nlast\n", "x".repeat(tool_view::MAX_SECTION));
        let oversized = rendered(&format!("```rust\n{body}```"), 80);
        assert_eq!(oversized, rendered(&format!("```\n{body}```"), 80));
        let lines = rendered("```not-a-language\nplain\n```", 80);
        assert_eq!(strings(&lines), ["plain"]);
        assert_eq!(span_style(&lines, "plain").fg, Some(theme().ui.emphasis));
    }

    #[test]
    fn open_fences_ignore_cached_highlights_until_closed() {
        let open = "```rust\nlet answer = 42;\n";
        let closed = format!("{open}```");
        let fences = parse(&closed, false, 80, None).fences;
        let mut cache = tool_view::HighlightCache::default();
        cache.wait(&fences);
        let render = |text| render_highlighted(text, false, 80, Some(&cache));
        let plain = rendered(open, 80);
        assert_eq!(render(open), plain);
        assert_ne!(render(&closed), plain);
    }

    #[test]
    fn table_headers_have_heading_precedence_even_in_borderless_fallback() {
        let (bold, underlined) = (Modifier::BOLD, Modifier::UNDERLINED);
        for width in [1, 80] {
            let lines = rendered(
                "| **H** | *I* | [L](u) | `C` |\n| --- | --- | --- | --- |\n| body | **B** | plain | plain |",
                width,
            );
            for (text, fg, modifiers) in [
                ("H", theme().ui.emphasis, bold),
                ("I", theme().ui.emphasis, bold),
                ("L", theme().ui.accent, bold | underlined),
                ("C", theme().ui.emphasis, bold),
                ("B", theme().ui.strong, Modifier::empty()),
            ] {
                assert_style(&lines, text, fg, modifiers);
            }
        }
    }

    /// Fences as entry layout finds them, in cleaned text.
    fn fences(source: &str) -> Vec<(String, String)> {
        let source = crate::tui::format::clean(source);
        let fences = parse(&source, false, 80, None).fences;
        let sections = fences.sections.into_iter();
        sections
            .map(|section| {
                let Section::Code {
                    source, language, ..
                } = section
                else {
                    panic!("only code sections")
                };
                (language, source.to_string())
            })
            .collect()
    }

    #[test]
    fn only_closed_named_fences_are_collected() {
        let rust = [("rust".to_owned(), "let x = 42;\n".to_owned())];
        // No prefix of a fence is closed; trailing text after the marker is.
        for source in [
            "```rust\nlet x = 42;\n```",
            "~~~~rust\nlet x = 42;\n~~~~",
            "> ```rust\n> let x = 42;\n> ```",
            "> - ~~~~rust\n>   let x = 42;\n>   ~~~~",
        ] {
            for end in 0..source.len() {
                assert!(fences(&source[..end]).is_empty(), "{:?}", &source[..end]);
            }
            for suffix in ["", "  \t", "\n\n```rust\nlet incomplete ="] {
                assert_eq!(fences(&format!("{source}{suffix}")), rust);
            }
        }
        let oversized = format!("```rust\n{}\n```", "x".repeat(tool_view::MAX_SECTION + 1));
        for source in [
            "~~~rust ~~~",
            "````rust\nlet x = 42;\n```",
            "```rust\nlet x = 42;\n``` trailing",
            "```rust\nlet x = 42;\n    ```",
            "> ```rust\n> let x = 42;\n\nOutside the quote",
            "- ```rust\n  let x = 42;\n\nOutside the list",
            "```\nnot labelled\n```\n\n    indented\n",
            &oversized,
        ] {
            assert!(fences(source).is_empty(), "{source:?}");
        }
        let source = "```rust extra\nlet café = 42;  \n\n```\n\n- ```sh\n  echo hi\n  ```\n";
        let expected = [("rust", "let café = 42;  \n\n"), ("sh", "echo hi\n")];
        let expected = expected.map(|(language, source)| (language.to_owned(), source.to_owned()));
        assert_eq!(fences(source), expected);
    }
}
