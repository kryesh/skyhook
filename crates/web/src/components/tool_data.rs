//! Tool calls show structured values. Copy uses the original payload, not the labels,
//! formatted source or detected JSON inside a text field.

use leptos::prelude::*;
use serde_json::Value;
use skyhook_display::code::Language;
use skyhook_display::tool::hints::{ARGUMENTS, Emphasis, Hints, NO_ARGUMENTS};
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement, KeyboardEvent, MouseEvent};

use super::{Code, CodeBlock, CopyButton, Kept, LineMark, Markdown, MarkdownSize};
use crate::conversation::tools::{OutputPart, ToolRow, array_shown, initial_branch};
use crate::workbench::counted;

#[component]
pub fn ToolSection(
    #[prop(into)] title: String,
    #[prop(optional)] tool: Option<String>,
    #[prop(optional)] inline: bool,
    #[prop(optional, into)] live: Signal<bool>,
    #[prop(into)] json: Signal<String>,
    children: Children,
) -> impl IntoView {
    view! {
        <section class="tool-data" class:tool-data-inline=inline>
            <div class="tool-data-bar">
                <h4 class:tool-data-live=live>
                    {tool.map(|tool| view! { <span class="tool-data-tool"><b>{tool}</b>" · "</span> })}
                    {move || if live.get() { "Live output".to_owned() } else { title.clone() }}
                </h4>
                <CopyButton text=json tip="Copy as JSON"/>
            </div>
            <div class="tool-data-fields">{children()}</div>
        </section>
    }
}

/// Arguments are fixed at admission. A job keeps its row as its state changes.
#[component]
pub fn ToolArguments(row: Memo<Option<ToolRow>>) -> impl IntoView {
    let json = Signal::derive(move || {
        row.with(|row| {
            row.as_ref()
                .map(|row| format!("{:#}", row.arguments()))
                .unwrap_or_default()
        })
    });
    let (tool, args) = row.with_untracked(|row| {
        let row = row.as_ref()?;
        Some((row.tool().to_owned(), row.arguments().clone()))
    })?;
    let fields = if args.as_object().is_some_and(serde_json::Map::is_empty) {
        view! { <span class="tool-data-muted">{NO_ARGUMENTS}</span> }.into_any()
    } else {
        data(args, Some(row))
    };
    Some(view! { <ToolSection title=ARGUMENTS tool json>{fields}</ToolSection> })
}

pub fn output_part(part: OutputPart) -> AnyView {
    match part {
        OutputPart::Data(value) => data(value, None),
        OutputPart::ScriptValue(value) => {
            // Show simple returns literally. Keep records and nested values interactive.
            let text = match value {
                Value::String(text) if !text.is_empty() => text,
                Value::Object(ref fields) if !fields.is_empty() => return data(value, None),
                Value::Array(ref items)
                    if array_shown(items.len()) < items.len()
                        || items.iter().any(|v| v.is_array() || v.is_object()) =>
                {
                    return data(value, None);
                }
                _ => value.to_string(),
            };
            view! { <span class="tool-data-return">{text}</span> }.into_any()
        }
        OutputPart::Label(label) => view! { <div class="tool-data-label">{label}</div> }.into_any(),
        OutputPart::Error(error) => view! { <div class="tool-data-error">{error}</div> }.into_any(),
        OutputPart::Notice(note) => view! { <div class="tool-data-muted">{note}</div> }.into_any(),
        OutputPart::Markdown(text) => {
            view! { <Markdown text size=MarkdownSize::Small/> }.into_any()
        }
        OutputPart::Text { text, language } => source(text, language, None),
    }
}

fn source(text: String, language: Option<Language>, mark: Option<LineMark>) -> AnyView {
    if text.is_empty() {
        return view! { <span class="tool-data-muted">"Empty text"</span> }.into_any();
    }
    let code = Code::Text {
        text,
        language,
        mark,
    };
    view! { <CodeBlock code plain=true/> }.into_any()
}

fn data(value: Value, arguments: Option<Memo<Option<ToolRow>>>) -> AnyView {
    match value {
        Value::String(text) if text.is_empty() => source(text, None, None),
        Value::String(text) => view! { <span class="tool-data-string">{text}</span> }.into_any(),
        Value::Object(ref fields) if !fields.is_empty() => Outline { arguments }.view(value),
        Value::Array(ref items) if !items.is_empty() => Outline { arguments }.view(value),
        _ => scalar(&value),
    }
}

/// Only argument fields carry source hints. Look them up in the original call,
/// even when a nested field is opened much later.
#[derive(Clone, Copy)]
struct Outline {
    arguments: Option<Memo<Option<ToolRow>>>,
}

impl Outline {
    fn view(self, value: Value) -> AnyView {
        view! {
            <div class="ol-tree" role="group" on:keydown=navigate>
                {self.rows(value, Some(0))}
            </div>
        }
        .into_any()
    }

    fn rows(self, value: Value, depth: Option<usize>) -> AnyView {
        match value {
            Value::Object(fields) => {
                let expand = depth.and_then(|d| initial_branch(fields.values(), d));
                fields
                    .into_iter()
                    .enumerate()
                    .map(|(i, (key, value))| {
                        self.member(key, value, depth.filter(|_| expand == Some(i)))
                    })
                    .collect_view()
                    .into_any()
            }
            Value::Array(items) => {
                let limit = array_shown(items.len());
                let expand = depth.and_then(|d| initial_branch(items[..limit].iter(), d));
                let mut rows = items.into_iter().enumerate().map(move |(i, value)| {
                    let index = view! { <span class="ol-index">{format!("[{i}]")}</span> };
                    self.node(index.into_any(), value, depth.filter(|_| expand == Some(i)))
                });
                let first = rows.by_ref().take(limit).collect_view();
                let more = (rows.len() > 0).then(|| show_more(rows));
                (first, more).into_any()
            }
            Value::String(text) => text.into_any(),
            _ => unreachable!("only groups and multiline text open"),
        }
    }

    fn member(self, key: String, value: Value, depth: Option<usize>) -> AnyView {
        if let Some(row) = self.arguments
            && let Some((language, emphasis)) = row.with_untracked(|row| {
                let row = row.as_ref()?;
                Hints::new(row.tool(), row.arguments()).source(&key)
            })
            && let Value::String(text) = value
        {
            let mark = match emphasis {
                Emphasis::Plain => None,
                Emphasis::Removed => Some(LineMark::Removed),
                Emphasis::Added => Some(LineMark::Added),
            };
            let block = source(text, language, mark);
            let name = emphasis.label(&key).into_owned();
            return view! {
                <div class="ol-node ol-leaf tool-data-block">
                    <div class="ol-row tool-data-label" tabindex="-1">{name}</div>{block}
                </div>
            }
            .into_any();
        }
        let key = view! { <span class="ol-key">{field(&key)}</span> };
        self.node(key.into_any(), value, depth)
    }

    fn node(self, key: AnyView, value: Value, depth: Option<usize>) -> AnyView {
        let (size, class, (keep, excerpt)) = match &value {
            Value::Object(fields) if !fields.is_empty() => {
                let entries = fields
                    .iter()
                    .map(|(key, value)| (preview_key(key), preview_item(value, false)).into_any());
                (
                    counted(fields.len() as u64, "field", "fields"),
                    "ol-children",
                    preview("{ ", entries, " }"),
                )
            }
            Value::Array(items) if !items.is_empty() => {
                let entries = items.iter().map(|v| preview_item(v, true));
                (
                    counted(items.len() as u64, "item", "items"),
                    "ol-children",
                    preview("[ ", entries, " ]"),
                )
            }
            Value::String(text) if text.contains('\n') => {
                let first = text.split('\n').next().unwrap_or_default();
                (
                    format!("{} lines", text.split('\n').count()),
                    "ol-lines",
                    (true, (quoted(first), " …").into_any()),
                )
            }
            _ => {
                return view! {
                    <div class="ol-node ol-leaf">
                        <div class="ol-row" tabindex="-1">
                            {key}<span class="ol-punctuation">":"</span>{scalar(&value)}
                        </div>
                    </div>
                }
                .into_any();
            }
        };
        let open = RwSignal::new(depth.is_some());
        view! {
            <div class="ol-node">
                <button class="ol-row" type="button" aria-expanded=move || open.get().to_string()
                    on:click=move |_| open.update(bool::toggle)>
                    {key}<span class="ol-size" class:ol-keep=keep>{size}</span>
                    <span class="ol-preview">{excerpt}</span>
                </button>
                <Kept shown=open class=class>{self.rows(value, depth.map(|d| d + 1))}</Kept>
            </div>
        }
        .into_any()
    }
}

fn show_more(mut rows: impl ExactSizeIterator<Item = AnyView> + Send + 'static) -> impl IntoView {
    let all = RwSignal::new(false);
    let expand = move |event: MouseEvent| {
        let button = event_target::<Element>(&event);
        let previous = button
            .parent_element()
            .and_then(|node| node.previous_element_sibling());
        all.set(true);
        request_animation_frame(move || {
            if let Some(first) = previous
                .and_then(|node| node.next_element_sibling())
                .and_then(|node| node.first_element_child())
            {
                super::focus(first.unchecked_ref());
            }
        });
    };
    move || {
        if all.get() {
            return rows.by_ref().collect_view().into_any();
        }
        view! {
            <div class="ol-node">
                <button type="button" class="ol-row ol-more" on:click=expand>
                    {format!("Show {} more", rows.len())}
                </button>
            </div>
        }
        .into_any()
    }
}

fn field(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_$-".contains(&c))
    {
        key.to_owned()
    } else {
        serde_json::to_string(key).expect("JSON key")
    }
}

fn scalar(value: &Value) -> AnyView {
    let class = match value {
        Value::String(text) => return quoted(text),
        Value::Number(_) => "ol-scalar ol-number",
        Value::Bool(_) => "ol-scalar ol-boolean",
        Value::Null => "ol-scalar ol-null",
        _ => "ol-punctuation",
    };
    view! { <span class=class>{value.to_string()}</span> }.into_any()
}

fn quoted(text: &str) -> AnyView {
    let escaped = serde_json::to_string(text).expect("JSON string");
    let inner = escaped[1..escaped.len() - 1].to_owned();
    view! {
        <span class="ol-scalar ol-string">
            <span class="ol-quote">"\""</span>{inner}<span class="ol-quote">"\""</span>
        </span>
    }
    .into_any()
}

/// Keep the count beside a folded preview only when the preview omits entries.
fn preview(
    left: &'static str,
    entries: impl ExactSizeIterator<Item = AnyView>,
    right: &'static str,
) -> (bool, AnyView) {
    let cut = entries.len() > 4;
    let entries = entries
        .take(if cut { 3 } else { 4 })
        .enumerate()
        .map(|(i, entry)| ((i != 0).then_some(", "), entry))
        .collect_view();
    (cut, (left, entries, cut.then_some(", …"), right).into_any())
}

fn preview_item(value: &Value, indexed: bool) -> AnyView {
    match value {
        Value::Array(items) if !items.is_empty() => {
            format!("[{}]", counted(items.len() as u64, "item", "items")).into_any()
        }
        Value::Object(fields) if !fields.is_empty() => {
            if indexed
                && let Some((key, value)) =
                    fields.iter().find(|(_, v)| !v.is_array() && !v.is_object())
            {
                let end = if fields.len() > 1 { ", … }" } else { " }" };
                ("{ ", preview_key(key), scalar(value), end).into_any()
            } else {
                "{…}".into_any()
            }
        }
        _ => scalar(value),
    }
}

fn preview_key(key: &str) -> AnyView {
    view! { <span class="ol-field">{field(key)}</span>": " }.into_any()
}

fn navigate(event: KeyboardEvent) {
    let row = event_target::<HtmlElement>(&event);
    if event.alt_key()
        || event.ctrl_key()
        || event.meta_key()
        || !row.matches(".ol-row").unwrap_or(false)
    {
        return;
    }
    let key = event.key();
    let expanded = row.get_attribute("aria-expanded");
    let target = match key.as_str() {
        "ArrowLeft" if expanded.as_deref() != Some("true") => row
            .closest(".ol-children")
            .ok()
            .flatten()
            .and_then(|children| children.previous_element_sibling()),
        "ArrowRight" if expanded.as_deref() != Some("false") => row
            .next_element_sibling()
            .and_then(|children| children.query_selector(".ol-row").ok().flatten()),
        "ArrowLeft" | "ArrowRight" => {
            row.click();
            None
        }
        "Home" | "End" | "ArrowUp" | "ArrowDown" => {
            let tree = row
                .closest(".ol-tree")
                .expect("selector")
                .expect("row in outline");
            let rows = tree
                .query_selector_all(".ol-row:not([hidden] *)")
                .expect("visible rows selector");
            let index = match key.as_str() {
                "Home" => Some(0),
                "End" => rows.length().checked_sub(1),
                _ => (0..rows.length())
                    .find(|i| row.is_same_node(rows.item(*i).as_ref()))
                    .and_then(|i| {
                        if key == "ArrowUp" {
                            i.checked_sub(1)
                        } else {
                            Some(i + 1)
                        }
                    }),
            };
            index
                .and_then(|i| rows.item(i))
                .map(|node| node.unchecked_into())
        }
        _ => return,
    };
    event.prevent_default();
    if let Some(target) = target {
        let _ = target.unchecked_into::<HtmlElement>().focus();
    }
}
