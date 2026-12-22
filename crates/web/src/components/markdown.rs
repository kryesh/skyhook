//! Markdown drawn as the nodes it reads as and never as markup. Text no one vouches for:
//! raw HTML stays words; an image shows from the data its address holds, or from the file
//! it names where the text is a session's, read through that session, and is otherwise the
//! link to where it is; a link away from the app opens only on a click, in a new tab, with
//! no referrer; a link to a file of a session opens it in the session's view of its files,
//! where there is one; any other address leads nowhere; code is monospace, a block of it a
//! code block in the language its fence names; a table's columns sort. Read in a reader's
//! measure, prose keeps a line short and tables and code take the width. A page of the docs is
//! read so: each heading named and linking to itself, its code with a copy, and each link to a
//! page or a heading leading where its holder says.

use std::sync::Arc;

use crate::{
    markdown::{
        Align, Block, Inline, ListItem, MessageBlocks, Picture, Target, nodes, plain, untrusted,
    },
    table::SortKey,
};
use leptos::prelude::*;
use skyhook_display::code::Language;

use super::{
    Cell, Check, CheckKind, Code, CodeBlock, Column, Content, DataTable, Icon, IconName, Image,
    Row, Sorted, Width,
};

/// Where the file a session's text names as an image is drawn from once read, given its
/// path: what the session's screen provides. Text read where none is provided shows such an
/// image as a link to it.
#[derive(Clone, Copy)]
pub struct FilePictures(pub Callback<String, Signal<Option<String>>>);

/// What opens the file or directory a session's text links to, given its path and the line
/// it names, while the session's screen has a view of its files to open it in. Text read
/// where there is none draws such a link as one that leads nowhere.
#[derive(Clone, Copy)]
pub struct FileLinks(pub Signal<Option<OpenPath>>);

/// What opens a path, at the line named where one is.
pub type OpenPath = Callback<(String, Option<std::num::NonZeroU32>)>;

/// The size Markdown is set in, beside its holder's own words.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MarkdownSize {
    #[default]
    Body,
    /// Under its holder's words: smaller, its code at the code size.
    Small,
    /// Leading what follows it.
    Lead,
}

#[component]
pub fn Markdown(
    #[prop(into)] text: Signal<String>,
    /// Set as a reader's text: larger, its lines further apart, its prose at a measure.
    #[prop(optional)]
    reader: bool,
    #[prop(optional)] size: MarkdownSize,
    /// In the muted ink, as words aside.
    #[prop(optional)]
    quiet: bool,
    /// One line among its holder's: a heading in it no larger than the words around it.
    #[prop(optional)]
    line: bool,
) -> impl IntoView {
    let blocks = Memo::new(move |_| {
        text.with(|text| nodes(text, untrusted, Picture::of))
            .into_iter()
            .map(Arc::new)
            .collect::<Vec<_>>()
    });
    markdown(blocks, reader, size, quiet, line)
}

pub(super) fn message(text: Signal<Arc<str>>, reader: bool) -> impl IntoView {
    let message = Memo::new_owning(move |held: Option<MessageBlocks>| {
        let mut held = held.unwrap_or_default();
        held.update(text.get());
        (held, true)
    });
    markdown(message, reader, MarkdownSize::Body, false, false)
}

// Keep each block mounted while its neighbours change. A fence keeps its parser
// for as long as the same language occupies that position.
fn markdown<T: AsRef<[Arc<Block>]> + Send + Sync + 'static>(
    blocks: Memo<T>,
    reader: bool,
    size: MarkdownSize,
    quiet: bool,
    line: bool,
) -> impl IntoView {
    let each = move || {
        blocks
            .with(|held| held.as_ref().to_vec())
            .into_iter()
            .enumerate()
    };
    let language = |block: &Block| match block {
        Block::Code { language, .. } => language.clone(),
        _ => None,
    };
    let key = move |(at, block): &(usize, Arc<Block>)| (*at, language(block));
    let draw = move |(at, initial): (usize, Arc<Block>)| {
        let block = Memo::new(move |_| blocks.with(|blocks| blocks.as_ref().get(at).cloned()));
        let Some(name) = language(&initial) else {
            return (move || {
                block
                    .get()
                    .map(|block| draw_block((*block).clone(), &Look::Text))
            })
            .into_any();
        };
        let text = Memo::new(move |_| match block.get().as_deref() {
            Some(Block::Code { text, .. }) => text.trim_end_matches('\n').to_owned(),
            _ => String::new(),
        });
        let code = Code::Growing {
            text,
            language: Language::Named(name),
        };
        view! { <CodeBlock code/> }.into_any()
    };
    view! {
        <div
            class="markdown"
            class:markdown-reader=reader
            class:markdown-small=size == MarkdownSize::Small
            class:markdown-lead=size == MarkdownSize::Lead
            class:markdown-quiet=quiet
            class:markdown-line=line
        >
            <For each key children=draw/>
        </div>
    }
}

/// A page of the docs, whose links to a page or a heading lead where `href` gives.
#[component]
pub fn MarkdownPage(
    blocks: Vec<Block>,
    #[prop(into)] href: Callback<Target, String>,
) -> impl IntoView {
    let look = Look::Page { href };
    let drawn = (blocks.into_iter())
        .map(|block| draw_block(block, &look))
        .collect_view();
    view! { <div class="markdown markdown-reader markdown-page">{drawn}</div> }
}

/// How the blocks are drawn: as text no one vouches for, or as a page of the docs.
#[derive(Clone)]
enum Look {
    Text,
    Page { href: Callback<Target, String> },
}

fn draw_block(block: Block, look: &Look) -> AnyView {
    match block {
        Block::Paragraph(inlines) => view! { <p>{inlines_view(inlines, look)}</p> }.into_any(),
        Block::Heading { level, id, inlines } => heading(level, id, inlines, look),
        Block::Code { language, text } => {
            let page = matches!(look, Look::Page { .. });
            let code = Code::Text {
                text: text.trim_end_matches('\n').to_owned(),
                language: language.map(Language::Named),
                mark: None,
            };
            let block = view! { <CodeBlock code=code/> };
            if page {
                view! { <div class="markdown-block">{block}</div> }.into_any()
            } else {
                block.into_any()
            }
        }
        Block::Quote(blocks) => {
            let blocks = blocks
                .into_iter()
                .map(|block| draw_block(block, look))
                .collect_view();
            view! { <blockquote>{blocks}</blockquote> }.into_any()
        }
        Block::List { start, items } => {
            let items = items.into_iter().map(|it| item(it, look)).collect_view();
            match start {
                Some(start) => view! { <ol start=start>{items}</ol> }.into_any(),
                None => view! { <ul>{items}</ul> }.into_any(),
            }
        }
        Block::Table {
            alignments,
            head,
            rows,
        } => table(&alignments, head, rows, look),
        Block::Rule => view! { <hr/> }.into_any(),
    }
}

fn heading(level: u8, id: Option<String>, inlines: Vec<Inline>, look: &Look) -> AnyView {
    let inner = inlines_view(inlines, look);
    let anchor = id.clone();
    // A page's sections are its headings below its title, which the docs mark in view.
    let section = (matches!(look, Look::Page { .. }) && level > 1).then_some("true");
    let named = match level {
        1 => view! { <h1 id=anchor>{inner}</h1> }.into_any(),
        2 => view! { <h2 id=anchor data-doc-heading=section>{inner}</h2> }.into_any(),
        3 => view! { <h3 id=anchor data-doc-heading=section>{inner}</h3> }.into_any(),
        4 => view! { <h4 id=anchor data-doc-heading=section>{inner}</h4> }.into_any(),
        5 => view! { <h5 id=anchor data-doc-heading=section>{inner}</h5> }.into_any(),
        _ => view! { <h6 id=anchor data-doc-heading=section>{inner}</h6> }.into_any(),
    };
    match (look, id) {
        (Look::Page { href, .. }, Some(id)) if level > 1 => {
            let to = href.run(Target::Fragment(id));
            view! {
                <div class="markdown-heading" data-sk-anchored="true">
                    {named}
                    <a href=to title="Link" data-sk-anchor="true" class="markdown-anchor">
                        <Icon icon=IconName::Link size=13/>
                    </a>
                </div>
            }
            .into_any()
        }
        _ => named,
    }
}

/// A table, as the client's tables are: each column a share of the width by how much its
/// cells hold, sortable, and its cells' words wrapping, in the order written until sorted.
fn table(
    alignments: &[Align],
    head: Vec<Vec<Inline>>,
    rows: Vec<Vec<Vec<Inline>>>,
    look: &Look,
) -> AnyView {
    // Count the words for each column's share as we take them for sorting.
    let mut sizes = vec![(0usize, 0usize); head.len()];
    let mut cell = |at: usize, inlines: Vec<Inline>, heading: bool| {
        let words = plain(&inlines);
        if let Some((total, longest)) = sizes.get_mut(at) {
            *total += words.chars().count();
            for word in words.split_whitespace() {
                *longest = (*longest).max(word.chars().count());
            }
        }
        let look = look.clone();
        let center = alignments.get(at) == Some(&Align::Center);
        let class = match at {
            _ if heading => "markdown-cell section-label",
            0 => "markdown-cell markdown-cell-first",
            at if at + 1 == sizes.len() => "markdown-cell markdown-cell-last",
            _ => "markdown-cell",
        };
        let draw = move || view! { <span class=class class:markdown-center=center>{inlines_view(inlines.clone(), &look)}</span> };
        (words, draw)
    };
    let head: Vec<_> = head
        .into_iter()
        .enumerate()
        .map(|(at, title)| cell(at, title, true))
        .collect();
    let rows: Vec<Row> = rows
        .into_iter()
        .enumerate()
        .map(|(key, row)| {
            let cells = row
                .into_iter()
                .enumerate()
                .map(|(at, inlines)| {
                    let (words, draw) = cell(at, inlines, false);
                    Cell::of(Content::view(draw)).sorted(SortKey::Text(words))
                })
                .collect();
            Row::new(key.to_string(), cells)
        })
        .collect();
    let columns = head
        .into_iter()
        .enumerate()
        .map(|(at, (title, draw))| {
            let (total, longest) = sizes[at];
            let mean = total as f32 / (rows.len() + 1) as f32;
            let share = ((mean / 10.0).max(longest as f32 / 11.0) * 2.0).round() / 2.0;
            Column {
                right: alignments.get(at) == Some(&Align::Right),
                heading: Some(draw.into()),
                ..Column::new(title, Width::Fr(share.clamp(1.0, 2.5))).sorts(at)
            }
        })
        .collect::<Vec<_>>();
    let sort = RwSignal::new(None::<Sorted<usize>>);
    view! {
        <div class="markdown-block">
            <DataTable
                columns=columns
                rows=Signal::stored(rows)
                key="markdown"
                dense=true
                sort=sort
                on_sort=move |sorted| sort.set(Some(sorted))
            />
        </div>
    }
    .into_any()
}

fn item(item: ListItem, look: &Look) -> impl IntoView {
    let task = item.task.map(|done| {
        view! {
            <span class="markdown-task">
                <Check kind=CheckKind::Box checked=done disabled=true on_toggle=|_| {}/>
            </span>
        }
    });
    let blocks = item
        .blocks
        .into_iter()
        .map(|block| draw_block(block, look))
        .collect_view();
    view! { <li>{task}{blocks}</li> }
}

fn inlines_view(inlines: Vec<Inline>, look: &Look) -> AnyView {
    inlines
        .into_iter()
        .map(|it| inline(it, look))
        .collect_view()
        .into_any()
}

fn inline(inline: Inline, look: &Look) -> AnyView {
    match inline {
        Inline::Text(text) => text.into_any(),
        Inline::Code(code) => view! { <code>{code}</code> }.into_any(),
        Inline::Emphasis(inlines) => view! { <em>{inlines_view(inlines, look)}</em> }.into_any(),
        Inline::Strong(inlines) => {
            view! { <strong>{inlines_view(inlines, look)}</strong> }.into_any()
        }
        Inline::Strike(inlines) => view! { <s>{inlines_view(inlines, look)}</s> }.into_any(),
        Inline::Break => view! { <br/> }.into_any(),
        Inline::Image { picture, inlines } => {
            let alt = plain(&inlines);
            let source = match picture {
                Picture::Data(address) => Signal::stored(Some(address)),
                Picture::File(path) => use_context::<FilePictures>()
                    .map_or_else(|| Signal::stored(None), |files| files.0.run(path)),
            };
            let look = look.clone();
            let unshown = move || {
                view! { <span class="markdown-inert">{inlines_view(inlines.clone(), &look)}</span> }
            };
            view! { <Image source=source alt=alt unshown=unshown/> }.into_any()
        }
        Inline::Link { target, inlines } => {
            let inner = inlines_view(inlines, look);
            match (target, look) {
                (Target::External(href), Look::Text) => view! {
                    <a href=href target="_blank" rel="noopener noreferrer" referrerpolicy="no-referrer">{inner}</a>
                }
                .into_any(),
                (Target::External(href), Look::Page { .. }) => view! {
                    <a href=href target="_blank" rel="noopener noreferrer" referrerpolicy="no-referrer">
                        {inner}
                        <span class="markdown-external"><Icon icon=IconName::External size=10/></span>
                    </a>
                }
                .into_any(),
                (Target::File { path, line }, Look::Text) => {
                    match use_context::<FileLinks>().and_then(|links| links.0.get()) {
                        Some(open) => view! {
                            <button type="button" class="markdown-file" on:click=move |_| open.run((path.clone(), line))>{inner}</button>
                        }
                        .into_any(),
                        None => view! { <span class="markdown-inert">{inner}</span> }.into_any(),
                    }
                }
                (Target::Inert | Target::File { .. }, _) => view! { <span class="markdown-inert">{inner}</span> }.into_any(),
                (target, Look::Page { href, .. }) => view! { <a href=href.run(target)>{inner}</a> }.into_any(),
                // Text no one vouches for leads to no place of the app's own.
                (_, Look::Text) => view! { <span class="markdown-inert">{inner}</span> }.into_any(),
            }
        }
    }
}
