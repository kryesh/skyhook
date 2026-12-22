//! Markdown as a tree of nodes a front end draws, never as markup: raw HTML in the text is
//! words, an image is what its reader shows of where it is, or else a link to it, and every
//! link is what its reader's resolver makes of it.

use std::num::NonZeroU32;
use std::sync::Arc;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Tag};
use skyhook_markdown::{Prose, events};

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Paragraph(Vec<Inline>),
    Heading {
        level: u8,
        /// What its page names it by, where its reader names headings.
        id: Option<String>,
        inlines: Vec<Inline>,
    },
    Code {
        language: Option<String>,
        text: String,
    },
    Quote(Vec<Block>),
    List {
        /// The number of its first item, where it is numbered.
        start: Option<u64>,
        items: Vec<ListItem>,
    },
    Table {
        alignments: Vec<Align>,
        head: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
    Rule,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ListItem {
    /// A task's item: whether it is done.
    pub task: Option<bool>,
    pub blocks: Vec<Block>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    None,
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Inline {
    Text(String),
    Code(String),
    Emphasis(Vec<Inline>),
    Strong(Vec<Inline>),
    Strike(Vec<Inline>),
    Link {
        target: Target,
        inlines: Vec<Inline>,
    },
    /// An image its reader shows, named by its words.
    Image {
        picture: Picture,
        inlines: Vec<Inline>,
    },
    /// A hard line break.
    Break,
}

/// Where an image shown is: in the text itself, or in a file the reader reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Picture {
    /// A `data:` address of an image, which holds the image itself.
    Data(String),
    /// A path: absolute, or under the workspace of the session the text is of.
    File(String),
}

impl Picture {
    /// What an image's address in text no one vouches for shows: a data image, or the file
    /// it names. Anything else names nothing shown, and the image is a link to where it is.
    #[must_use]
    pub fn of(address: &str) -> Option<Self> {
        let address = address.trim();
        match scheme(address) {
            Some((scheme, rest)) if scheme == "data" => (rest.to_ascii_lowercase())
                .starts_with("image/")
                .then(|| Self::Data(address.to_owned())),
            _ => file(address).map(|path| Self::File(path.to_owned())),
        }
    }
}

/// The file on the session's machine `address` names, by its path: written as one,
/// absolute or in the workspace, or as a `file:` address naming no host or this one, whose
/// query and fragment are no part of its path. A web address, any other address and an
/// empty one name none.
#[must_use]
pub fn file(address: &str) -> Option<&str> {
    let path = match scheme(address) {
        Some((scheme, rest)) if scheme == "file" => {
            let path = match rest.strip_prefix("//") {
                Some(named) => {
                    let (host, path) = named.split_at(named.find('/')?);
                    (host.is_empty() || host.eq_ignore_ascii_case("localhost")).then_some(path)?
                }
                None => rest,
            };
            path.split(['?', '#']).next().unwrap_or_default()
        }
        Some(_) => return None,
        // An address with no scheme that starts with two slashes names a host.
        None if address.starts_with("//") => return None,
        None => address,
    };
    (!path.is_empty()).then_some(path)
}

/// The path `path` names read from the directory `dir`, its parts joined by `/`: from the
/// top where it starts with `/`, each `.` left out and each `..` taking back the part before
/// it, by the text alone.
#[must_use]
pub fn joined(dir: &str, path: &str) -> String {
    let from = if path.starts_with('/') { "" } else { dir };
    let mut parts = Vec::new();
    for part in from.split('/').chain(path.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// The scheme `address` names, in lower case, and what follows its colon: a letter, then
/// letters, digits, `+`, `-` or `.`. One letter alone is a drive, which a path on Windows
/// starts with, and names none.
#[must_use]
pub fn scheme(address: &str) -> Option<(String, &str)> {
    let (scheme, rest) = address.split_once(':')?;
    let named = scheme.len() > 1
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && (scheme.chars()).all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
    named.then(|| (scheme.to_ascii_lowercase(), rest))
}

/// Where a link leads, as its reader resolves its address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Away from the app: opened only on a click, in a new tab, with no referrer.
    External(String),
    /// A file or a directory on the session's machine, by its path as [`file`] reads it,
    /// and the line of it the address names, where it names one.
    File {
        path: String,
        line: Option<NonZeroU32>,
    },
    /// A page of the app's own, at a place in it where a fragment names one.
    Route {
        path: String,
        fragment: Option<String>,
    },
    /// A place in the page shown.
    Fragment(String),
    /// Nowhere: the link is drawn and does nothing.
    Inert,
}

/// How an address in text no one vouches for resolves: a web address leads away from the
/// app; one naming a file leads to it, at the line a fragment `#L42` or a trailing `:42`
/// names; anything else, a script's address among them, nowhere.
#[must_use]
pub fn untrusted(address: &str) -> Target {
    let address = address.trim();
    let lower = address.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return Target::External(address.to_owned());
    }
    // A trailing line is taken off before the rest is read, so a top-level file's name and
    // its line never read as a scheme and what follows it.
    let (address, line) = match address.rsplit_once(':') {
        Some((path, line)) if !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()) => {
            (path, Some(line))
        }
        _ => (address, None),
    };
    let (address, line) = match address.split_once('#') {
        Some((address, fragment)) => (address, line.or(fragment.strip_prefix('L'))),
        None => (address, line),
    };
    match file(address) {
        None => Target::Inert,
        Some(path) => Target::File {
            path: path.to_owned(),
            line: line.and_then(|line| line.parse().ok()),
        },
    }
}

/// How deep blocks and inlines nest before what is deeper reads as words.
const DEEPEST: usize = 48;

/// `text`'s blocks, each link's address resolved by `resolve`, and each image shown where
/// `picture` names what its address shows, else a link to it.
#[must_use]
pub fn nodes(
    text: &str,
    resolve: impl Fn(&str) -> Target,
    picture: impl Fn(&str) -> Option<Picture>,
) -> Vec<Block> {
    read(text, resolve, picture, |_, _| {})
}

/// The parsed blocks already on screen. A replacement never inherits blocks
/// by identity or length alone.
#[derive(Default)]
pub struct MessageBlocks {
    source: Arc<str>,
    through: usize,
    count: usize,
    blocks: Vec<Arc<Block>>,
}

impl AsRef<[Arc<Block>]> for MessageBlocks {
    fn as_ref(&self) -> &[Arc<Block>] {
        &self.blocks
    }
}

impl MessageBlocks {
    pub fn update(&mut self, text: Arc<str>) {
        if !text.starts_with(&self.source[..self.through]) || !Prose::resumes(&text, self.through) {
            self.through = 0;
            self.count = 0;
        }
        let start = self.through;
        self.blocks.truncate(self.count);
        let suffix = read(&text[start..], untrusted, Picture::of, |end, count| {
            self.through = start + end;
            self.count = self.blocks.len() + count;
        });
        self.blocks.extend(suffix.into_iter().map(Arc::new));
        self.source = text;
    }
}

fn read(
    text: &str,
    resolve: impl Fn(&str) -> Target,
    picture: impl Fn(&str) -> Option<Picture>,
    mut keep: impl FnMut(usize, usize),
) -> Vec<Block> {
    let mut prose = Prose::default();
    let mut stack = vec![Open::Root(Vec::new())];
    // Past the deepest nesting drawn, what opens reads as its words, gathered in one frame
    // at the bound: the tree stays shallow whatever the text, so nothing that walks it
    // runs out of stack, and each word is put once, so the work is the text's length.
    let mut deeper = 0usize;
    for (event, range) in events(text) {
        match event {
            Event::Start(_) if stack.len() > DEEPEST => {
                if deeper == 0 {
                    stack.push(Open::Words(Vec::new()));
                }
                deeper += 1;
            }
            Event::End(_) if deeper > 1 => deeper -= 1,
            Event::Start(tag) => stack.push(open(tag, &resolve, &picture)),
            Event::End(tag) => {
                deeper = deeper.saturating_sub(1);
                let closed = stack.pop().expect("an end closes what a start opened");
                let parent = stack.last_mut().expect("the root is never closed");
                close(closed, parent);
                if let Open::Root(blocks) = parent
                    && let Some(end) = prose.end(text, tag, &range)
                {
                    keep(end, blocks.len());
                }
            }
            Event::Text(words) | Event::Html(words) | Event::InlineHtml(words) => {
                inline(&mut stack, Inline::Text(words.into_string()));
            }
            Event::Code(code) => inline(&mut stack, Inline::Code(code.into_string())),
            Event::InlineMath(math) | Event::DisplayMath(math) => {
                inline(&mut stack, Inline::Code(math.into_string()));
            }
            Event::FootnoteReference(name) => {
                inline(&mut stack, Inline::Text(format!("[{name}]")));
            }
            Event::SoftBreak => inline(&mut stack, Inline::Text(" ".to_owned())),
            Event::HardBreak => inline(&mut stack, Inline::Break),
            Event::Rule => block(&mut stack, Block::Rule),
            Event::TaskListMarker(done) => {
                if let Some(Open::Item { task, .. }) = stack.last_mut() {
                    *task = Some(done);
                }
            }
        }
    }
    match stack.pop() {
        Some(Open::Root(blocks)) => blocks,
        _ => Vec::new(),
    }
}

/// What is being read into: the blocks or the words of an element not yet closed.
enum Open {
    Root(Vec<Block>),
    Paragraph(Vec<Inline>),
    Heading(u8, Vec<Inline>),
    Code(Option<String>, String),
    Quote(Vec<Block>),
    List(Option<u64>, Vec<ListItem>),
    Item {
        task: Option<bool>,
        blocks: Vec<Block>,
        words: Vec<Inline>,
    },
    Table(Vec<Align>, Vec<Vec<Inline>>, Vec<Vec<Vec<Inline>>>),
    Head(Vec<Vec<Inline>>),
    Row(Vec<Vec<Inline>>),
    Cell(Vec<Inline>),
    Emphasis(Vec<Inline>),
    Strong(Vec<Inline>),
    Strike(Vec<Inline>),
    Link(Target, Vec<Inline>),
    Image(Picture, Vec<Inline>),
    /// Anything else this reads as its words alone, such as a footnote's definition.
    Words(Vec<Inline>),
}

fn open(
    tag: Tag<'_>,
    resolve: &impl Fn(&str) -> Target,
    picture: &impl Fn(&str) -> Option<Picture>,
) -> Open {
    match tag {
        Tag::Paragraph => Open::Paragraph(Vec::new()),
        Tag::Heading { level, .. } => Open::Heading(rank(level), Vec::new()),
        Tag::CodeBlock(kind) => {
            // The language is the info string's first word, what follows a comma aside.
            let language = match kind {
                CodeBlockKind::Fenced(info) => (info
                    .split(|c: char| c == ',' || c.is_whitespace()))
                .next()
                .filter(|language| !language.is_empty())
                .map(str::to_owned),
                CodeBlockKind::Indented => None,
            };
            Open::Code(language, String::new())
        }
        Tag::BlockQuote(_) => Open::Quote(Vec::new()),
        Tag::List(start) => Open::List(start, Vec::new()),
        Tag::Item => Open::Item {
            task: None,
            blocks: Vec::new(),
            words: Vec::new(),
        },
        Tag::Table(alignments) => Open::Table(
            alignments.into_iter().map(align).collect(),
            Vec::new(),
            Vec::new(),
        ),
        Tag::TableHead => Open::Head(Vec::new()),
        Tag::TableRow => Open::Row(Vec::new()),
        Tag::TableCell => Open::Cell(Vec::new()),
        Tag::Emphasis => Open::Emphasis(Vec::new()),
        Tag::Strong => Open::Strong(Vec::new()),
        Tag::Strikethrough => Open::Strike(Vec::new()),
        Tag::Image { dest_url, .. } if let Some(picture) = picture(&dest_url) => {
            Open::Image(picture, Vec::new())
        }
        Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
            Open::Link(resolve(&dest_url), Vec::new())
        }
        _ => Open::Words(Vec::new()),
    }
}

fn rank(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn align(alignment: Alignment) -> Align {
    match alignment {
        Alignment::None => Align::None,
        Alignment::Left => Align::Left,
        Alignment::Center => Align::Center,
        Alignment::Right => Align::Right,
    }
}

/// Put `closed`, now ended, into `parent`.
fn close(closed: Open, parent: &mut Open) {
    match closed {
        Open::Paragraph(inlines) => put_block(parent, Block::Paragraph(inlines)),
        Open::Heading(level, inlines) => put_block(
            parent,
            Block::Heading {
                level,
                id: None,
                inlines,
            },
        ),
        Open::Code(language, text) => put_block(parent, Block::Code { language, text }),
        Open::Quote(blocks) => put_block(parent, Block::Quote(blocks)),
        Open::List(start, items) => put_block(parent, Block::List { start, items }),
        Open::Item {
            task,
            mut blocks,
            words,
        } => {
            if !words.is_empty() {
                blocks.push(Block::Paragraph(words));
            }
            if let Open::List(_, items) = parent {
                items.push(ListItem { task, blocks });
            }
        }
        Open::Table(alignments, head, rows) => put_block(
            parent,
            Block::Table {
                alignments,
                head,
                rows,
            },
        ),
        Open::Head(cells) => {
            if let Open::Table(_, head, _) = parent {
                *head = cells;
            }
        }
        Open::Row(cells) => {
            if let Open::Table(_, _, rows) = parent {
                rows.push(cells);
            }
        }
        Open::Cell(inlines) => match parent {
            Open::Head(cells) | Open::Row(cells) => cells.push(inlines),
            _ => put_inlines(parent, inlines),
        },
        Open::Emphasis(inlines) => put_inline(parent, Inline::Emphasis(inlines)),
        Open::Strong(inlines) => put_inline(parent, Inline::Strong(inlines)),
        Open::Strike(inlines) => put_inline(parent, Inline::Strike(inlines)),
        Open::Link(target, inlines) => put_inline(parent, Inline::Link { target, inlines }),
        Open::Image(picture, inlines) => put_inline(parent, Inline::Image { picture, inlines }),
        Open::Words(inlines) => match parent {
            Open::Root(_) | Open::Quote(_) => put_block(parent, Block::Paragraph(inlines)),
            _ => put_inlines(parent, inlines),
        },
        Open::Root(_) => {}
    }
}

fn put_block(parent: &mut Open, child: Block) {
    match parent {
        Open::Root(blocks) | Open::Quote(blocks) => blocks.push(child),
        Open::Item { blocks, words, .. } => {
            if !words.is_empty() {
                blocks.push(Block::Paragraph(std::mem::take(words)));
            }
            blocks.push(child);
        }
        // A block where only words go reads as its words.
        other => {
            if let Block::Paragraph(inlines) | Block::Heading { inlines, .. } = child {
                put_inlines(other, inlines);
            }
        }
    }
}

fn put_inline(parent: &mut Open, child: Inline) {
    match parent {
        Open::Paragraph(inlines)
        | Open::Heading(_, inlines)
        | Open::Cell(inlines)
        | Open::Emphasis(inlines)
        | Open::Strong(inlines)
        | Open::Strike(inlines)
        | Open::Link(_, inlines)
        | Open::Image(_, inlines)
        | Open::Item { words: inlines, .. } => match (inlines.last_mut(), child) {
            // Words read on from the words before them as one run.
            (Some(Inline::Text(before)), Inline::Text(words)) => before.push_str(&words),
            (_, child) => inlines.push(child),
        },
        // Words gathered past the deepest nesting keep each element's words a run apart.
        Open::Words(inlines) => inlines.push(child),
        Open::Code(_, text) => {
            if let Inline::Text(words) = child {
                text.push_str(&words);
            }
        }
        Open::Root(_) | Open::Quote(_) => put_block(parent, Block::Paragraph(vec![child])),
        Open::List(..) | Open::Table(..) | Open::Head(_) | Open::Row(_) => {
            put_inlines(parent, vec![child]);
        }
    }
}

/// Put `inlines` into `parent`; where only items, rows or cells go, as one of those, so
/// no word is lost.
fn put_inlines(parent: &mut Open, inlines: Vec<Inline>) {
    match parent {
        Open::List(_, items) => items.push(ListItem {
            task: None,
            blocks: vec![Block::Paragraph(inlines)],
        }),
        Open::Table(_, _, rows) => rows.push(vec![inlines]),
        Open::Head(cells) | Open::Row(cells) => cells.push(inlines),
        _ => {
            for inline in inlines {
                put_inline(parent, inline);
            }
        }
    }
}

fn inline(stack: &mut [Open], child: Inline) {
    if let Some(top) = stack.last_mut() {
        put_inline(top, child);
    }
}

fn block(stack: &mut [Open], child: Block) {
    if let Some(top) = stack.last_mut() {
        put_block(top, child);
    }
}

/// A page's words, as read: its code's among them.
pub fn plain(inlines: &[Inline]) -> String {
    fn put(inlines: &[Inline], out: &mut String) {
        for inline in inlines {
            match inline {
                Inline::Text(text) | Inline::Code(text) => out.push_str(text),
                Inline::Emphasis(inner) | Inline::Strong(inner) | Inline::Strike(inner) => {
                    put(inner, out)
                }
                Inline::Link { inlines, .. } | Inline::Image { inlines, .. } => put(inlines, out),
                Inline::Break => out.push(' '),
            }
        }
    }
    let mut out = String::new();
    put(inlines, &mut out);
    out
}

/// The words of `block`, but its code's, put after `out`'s.
pub fn words(block: &Block, out: &mut String) {
    let mut put = |text: &str| {
        let text = text.trim();
        if !text.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(text);
        }
    };
    match block {
        Block::Paragraph(inlines) | Block::Heading { inlines, .. } => put(&plain(inlines)),
        Block::Quote(blocks) => blocks.iter().for_each(|block| words(block, out)),
        Block::List { items, .. } => {
            for ListItem { blocks, .. } in items {
                blocks.iter().for_each(|block| words(block, out));
            }
        }
        Block::Table { head, rows, .. } => {
            head.iter()
                .chain(rows.iter().flatten())
                .for_each(|cell| put(&plain(cell)));
        }
        Block::Code { .. } | Block::Rule => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamed_messages_match_a_whole_read_even_when_a_reference_resolves_late() {
        let mut shown = MessageBlocks::default();
        let mut check = |text: &str| {
            shown.update(text.into());
            let whole = nodes(text, untrusted, Picture::of);
            assert!(shown.blocks.iter().map(Arc::as_ref).eq(&whole), "{text:?}");
        };
        let text = "One *word*.\n\n## Two\n\n**Hello**\n\n[see][ref]\n\n```txt\n# heading\n\n```\n\n[ref]: /path";
        for end in 0..=text.len() {
            check(&text[..end]);
        }
        check(&text.replace("One", "New"));
        check("Short");
        check("one\n\n- list\n\n- item");
        check("one\n\n- list\n\n- item\n    continuation");
    }

    fn text(words: &str) -> Inline {
        Inline::Text(words.to_owned())
    }

    #[test]
    fn markup_is_words_and_links_resolve_as_their_reader_says() {
        let source = "<b>bold</b> [run](javascript:alert(1)) [site](https://x.test/)\n\n<script>alert(1)</script>\n";
        let blocks = nodes(source, untrusted, Picture::of);
        let Block::Paragraph(inlines) = &blocks[0] else {
            panic!("the first block is a paragraph: {blocks:?}");
        };
        assert_eq!(inlines[0], text("<b>bold</b> "));
        assert!(inlines.contains(&Inline::Link {
            target: Target::Inert,
            inlines: vec![text("run")]
        }));
        assert!(inlines.contains(&Inline::Link {
            target: Target::External("https://x.test/".to_owned()),
            inlines: vec![text("site")],
        }));
        assert_eq!(
            blocks[1],
            Block::Paragraph(vec![text("<script>alert(1)</script>\n")])
        );
        // A reader of its own pages resolves their addresses to its routes.
        let docs = |address: &str| match address.split_once(".md") {
            Some((path, rest)) => Target::Route {
                path: path.to_owned(),
                fragment: rest.strip_prefix('#').map(str::to_owned),
            },
            None => untrusted(address),
        };
        let blocks = nodes("- [Server](guide/server.md#tls)\n", docs, |_| None);
        let Block::List { items, .. } = &blocks[0] else {
            panic!("a list: {blocks:?}");
        };
        assert_eq!(
            items[0].blocks,
            vec![Block::Paragraph(vec![Inline::Link {
                target: Target::Route {
                    path: "guide/server".to_owned(),
                    fragment: Some("tls".to_owned())
                },
                inlines: vec![text("Server")],
            }])]
        );
        // A fence's language is its info string's first word, what follows a comma aside.
        let blocks = nodes(
            "```rust,ignore\nfn main() {}\n```\n",
            untrusted,
            Picture::of,
        );
        let Block::Code { language, .. } = &blocks[0] else {
            panic!("code: {blocks:?}");
        };
        assert_eq!(language.as_deref(), Some("rust"));
    }

    /// In text no one vouches for, an image shows from a data image, and an image shows and
    /// a link leads to the file an address names: a path, absolute or in the workspace, or
    /// a `file:` address naming no host or this one, its query no part of the path, a link's
    /// at the line a fragment `#L42` or a trailing `:42` names. A web address leads away; an address of any other scheme
    /// or host, and data of another kind, show nothing and lead nowhere, and an image of
    /// what shows nothing stays what a link to it is.
    #[test]
    fn an_address_names_a_file_data_a_web_page_or_nothing() {
        let png = "data:image/png;base64,iVBORw0KGgo=";
        let shown = |path: &str| Some(Picture::File(path.to_owned()));
        let to = |path: &str, line| Target::File {
            path: path.to_owned(),
            line: NonZeroU32::new(line),
        };
        let away = |address: &str| Target::External(address.to_owned());
        let addresses = [
            (png, Some(Picture::Data(png.to_owned())), Target::Inert),
            (
                "shots/a b.png",
                shown("shots/a b.png"),
                to("shots/a b.png", 0),
            ),
            (
                "/srv/plot.svg",
                shown("/srv/plot.svg"),
                to("/srv/plot.svg", 0),
            ),
            (
                "C:\\work\\a.png",
                shown("C:\\work\\a.png"),
                to("C:\\work\\a.png", 0),
            ),
            (
                "file:///srv/a.png",
                shown("/srv/a.png"),
                to("/srv/a.png", 0),
            ),
            (
                "FILE://LocalHost/srv/a.png",
                shown("/srv/a.png"),
                to("/srv/a.png", 0),
            ),
            ("file:/srv/a.png", shown("/srv/a.png"), to("/srv/a.png", 0)),
            (
                "file:///w/src/a.rs?x=1#L3",
                shown("/w/src/a.rs"),
                to("/w/src/a.rs", 3),
            ),
            (
                "crates/skyhook/",
                shown("crates/skyhook/"),
                to("crates/skyhook/", 0),
            ),
            ("src/a.rs#L42", shown("src/a.rs#L42"), to("src/a.rs", 42)),
            ("src/a.rs:42", shown("src/a.rs:42"), to("src/a.rs", 42)),
            ("main.rs:42", None, to("main.rs", 42)),
            ("guide.md#tls", shown("guide.md#tls"), to("guide.md", 0)),
            ("https://x.test/a.png", None, away("https://x.test/a.png")),
            ("HTTP://x.test/a.png", None, away("HTTP://x.test/a.png")),
            ("//x.test/a.png", None, Target::Inert),
            ("data:text/html,<b>x</b>", None, Target::Inert),
            ("javascript:alert(1)", None, Target::Inert),
            ("file://build-1/srv/a.png", None, Target::Inert),
            ("file://", None, Target::Inert),
            ("", None, Target::Inert),
        ];
        for (address, picture, target) in addresses {
            let read = (Picture::of(address), untrusted(address));
            assert_eq!(read, (picture, target), "{address}");
        }
        let source = "![plot](</srv/work/plot.png>) ![shot](https://x.test/a.png)\n";
        let blocks = nodes(source, untrusted, Picture::of);
        assert_eq!(
            blocks,
            [Block::Paragraph(vec![
                Inline::Image {
                    picture: Picture::File("/srv/work/plot.png".to_owned()),
                    inlines: vec![text("plot")],
                },
                text(" "),
                Inline::Link {
                    target: Target::External("https://x.test/a.png".to_owned()),
                    inlines: vec![text("shot")],
                },
            ])]
        );
    }

    /// How deep `blocks` nest, a block's inlines counted.
    fn depth(blocks: &[Block]) -> usize {
        fn nest(inline: &Inline) -> usize {
            match inline {
                Inline::Emphasis(inner) | Inline::Strong(inner) | Inline::Strike(inner) => {
                    1 + inner.iter().map(nest).max().unwrap_or(0)
                }
                Inline::Link { inlines, .. } | Inline::Image { inlines, .. } => {
                    1 + inlines.iter().map(nest).max().unwrap_or(0)
                }
                _ => 0,
            }
        }
        let block = |block: &Block| match block {
            Block::Quote(inner) => 1 + depth(inner),
            Block::List { items, .. } => {
                1 + items
                    .iter()
                    .map(|item| depth(&item.blocks))
                    .max()
                    .unwrap_or(0)
            }
            Block::Paragraph(inlines) | Block::Heading { inlines, .. } => {
                1 + inlines.iter().map(nest).max().unwrap_or(0)
            }
            _ => 1,
        };
        blocks.iter().map(block).max().unwrap_or(0)
    }

    /// Every word of `blocks`, in the order written.
    fn words(blocks: &[Block]) -> Vec<&str> {
        fn of_inline<'a>(inline: &'a Inline, out: &mut Vec<&'a str>) {
            match inline {
                Inline::Text(text) | Inline::Code(text) => out.extend(text.split_whitespace()),
                Inline::Emphasis(inner) | Inline::Strong(inner) | Inline::Strike(inner) => {
                    inner.iter().for_each(|child| of_inline(child, out));
                }
                Inline::Link { inlines, .. } | Inline::Image { inlines, .. } => {
                    inlines.iter().for_each(|child| of_inline(child, out))
                }
                Inline::Break => {}
            }
        }
        fn of_block<'a>(block: &'a Block, out: &mut Vec<&'a str>) {
            let inlines = |inlines: &'a [Inline], out: &mut Vec<&'a str>| {
                inlines.iter().for_each(|child| of_inline(child, out));
            };
            match block {
                Block::Paragraph(words) | Block::Heading { inlines: words, .. } => {
                    inlines(words, out)
                }
                Block::Code { text, .. } => out.extend(text.split_whitespace()),
                Block::Quote(inner) => inner.iter().for_each(|child| of_block(child, out)),
                Block::List { items, .. } => {
                    (items.iter())
                        .for_each(|item| item.blocks.iter().for_each(|child| of_block(child, out)));
                }
                Block::Table { head, rows, .. } => {
                    head.iter().for_each(|cell| inlines(cell, out));
                    (rows.iter().flatten()).for_each(|cell| inlines(cell, out));
                }
                Block::Rule => {}
            }
        }
        let mut out = Vec::new();
        blocks.iter().for_each(|child| of_block(child, &mut out));
        out
    }

    #[test]
    fn the_tree_stays_shallow_and_keeps_every_word_in_the_order_written() {
        // Far beyond the tree bound (and a 16-bit nesting counter), both blocks
        // and inlines must close back up without losing their contents.
        const DEEP: usize = DEEPEST + (1 << 16);
        let shallow = |text: &str| {
            let blocks = nodes(text, untrusted, Picture::of);
            let levels = depth(&blocks);
            assert!(levels <= DEEPEST + 2, "{levels}");
            blocks
        };
        for marker in [">", "- "] {
            let text = marker.repeat(DEEP) + " deep\n";
            assert_eq!(words(&shallow(&text)), ["deep"]);
        }
        // Over a megabyte of nested emphasis, including words on both sides of
        // the deepest point. Check the whole sequence, not just the middle.
        let emphasis = "*opening ".repeat(DEEP) + "deep " + &"closing* ".repeat(DEEP);
        let blocks = shallow(&emphasis);
        let written = words(&blocks);
        assert_eq!(written.len(), 2 * DEEP + 1);
        assert!(written[..DEEP].iter().all(|word| *word == "opening"));
        assert_eq!(written[DEEP], "deep");
        assert!(written[DEEP + 1..].iter().all(|word| *word == "closing"));

        // A table at each depth around the bound keeps its words: four tables, each a head
        // and a cell, each line of each quoted, a quoted blank line before each.
        let table = "\n| head |\n| --- |\n| cell |\n";
        let mut tables = String::new();
        for depth in DEEPEST - 2..DEEPEST + 2 {
            let quote = "> ".repeat(depth);
            for line in table.lines() {
                tables.push_str(&quote);
                tables.push_str(line);
                tables.push('\n');
            }
        }
        assert_eq!(words(&shallow(&tables)), ["head", "cell"].repeat(4));
        let blocks = nodes(
            "- first\n  ```\n  code\n  ```\n  after\n",
            untrusted,
            Picture::of,
        );
        let Block::List { items, .. } = &blocks[0] else {
            panic!("a list: {blocks:?}");
        };
        assert_eq!(
            items[0].blocks.last(),
            Some(&Block::Paragraph(vec![text("after")]))
        );
    }
}
