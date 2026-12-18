//! Tool calls show structured values. Copy uses the original payload, not the labels,
//! formatted source or detected JSON inside a text field.

use leptos::prelude::*;
use serde_json::Value;
use skyhook_display::code::Language;
use skyhook_display::tool::hints::{ARGUMENTS, Emphasis, Hints, NO_ARGUMENTS};

use super::{Code, CodeBlock, CopyButton, LineMark, Markdown, MarkdownSize};
use crate::conversation::tools::{OutputPart, ToolRow, columns};
use crate::workbench::counted;

#[component]
pub fn ToolSection(
    title: &'static str,
    #[prop(into)] json: Signal<String>,
    children: Children,
) -> impl IntoView {
    view! {
        <section class="tool-data">
            <div class="tool-data-bar">
                <h4>{title}</h4>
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
                .map(|row| format!("{:#}", row.arguments))
                .unwrap_or_default()
        })
    });
    row.with_untracked(|row| {
        let row = row.as_ref()?;
        let args = &row.arguments;
        let fields = if args.as_object().is_some_and(serde_json::Map::is_empty) {
            view! { <span class="tool-data-muted">{NO_ARGUMENTS}</span> }.into_any()
        } else {
            data(args, Some(Hints::new(&row.tool, args)), 0)
        };
        Some(view! { <ToolSection title=ARGUMENTS json>{fields}</ToolSection> })
    })
}

pub fn output_part(part: OutputPart) -> AnyView {
    match part {
        OutputPart::Data(value) => data(&value, None, 0),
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
        return scalar(&Value::String(text));
    }
    let code = Code::Text {
        text,
        language,
        mark,
    };
    view! { <CodeBlock code/> }.into_any()
}

fn scalar(value: &Value) -> AnyView {
    let (class, text) = match value {
        Value::String(s) if !s.is_empty() => ("tool-data-string", s.clone()),
        Value::Number(_) => ("tool-data-number", value.to_string()),
        Value::Bool(_) => ("tool-data-boolean", value.to_string()),
        Value::String(_) => ("tool-data-muted", "Empty text".into()),
        Value::Array(_) => ("tool-data-muted", "Empty list".into()),
        Value::Object(_) => ("tool-data-muted", "Empty object".into()),
        Value::Null => ("tool-data-muted", "null".into()),
    };
    view! { <span class=class>{text}</span> }.into_any()
}

fn data(value: &Value, hints: Option<Hints<'_>>, depth: usize) -> AnyView {
    let rows = match value {
        Value::Object(fields) if !fields.is_empty() => fields
            .iter()
            .map(|(key, value)| member(key, value, hints, depth))
            .collect_view(),
        Value::Array(items) if !items.is_empty() => {
            if let Some(columns) = columns(items)
                && !columns
                    .keys()
                    .any(|key| hints.is_some_and(|h| h.source(key).is_some()))
            {
                return table(items, columns);
            }
            items
                .iter()
                .enumerate()
                .map(|(index, item)| field(format!("{}.", index + 1), item, hints, depth))
                .collect_view()
        }
        _ => return scalar(value),
    };
    view! { <div class="tool-data-list">{rows}</div> }.into_any()
}

fn table(items: &[Value], columns: &serde_json::Map<String, Value>) -> AnyView {
    let headers = columns
        .keys()
        .cloned()
        .map(|key| view! { <th scope="col">{key}</th> })
        .collect_view();
    let rows = items
        .iter()
        .map(|item| {
            let cells = columns
                .keys()
                .map(|key| view! { <td>{scalar(&item[key])}</td> })
                .collect_view();
            view! { <tr>{cells}</tr> }
        })
        .collect_view();
    view! {
        <div class="tool-data-grid">
            <table><thead><tr>{headers}</tr></thead><tbody>{rows}</tbody></table>
        </div>
    }
    .into_any()
}

fn member(key: &str, value: &Value, hints: Option<Hints<'_>>, depth: usize) -> AnyView {
    if let Value::String(text) = value
        && let Some((language, emphasis)) = hints.and_then(|hints| hints.source(key))
    {
        let mark = match emphasis {
            Emphasis::Plain => None,
            Emphasis::Removed => Some(LineMark::Removed),
            Emphasis::Added => Some(LineMark::Added),
        };
        let block = source(text.clone(), language, mark);
        let name = emphasis.label(key).into_owned();
        return view! {
            <div class="tool-data-block"><div class="tool-data-label">{name}</div>{block}</div>
        }
        .into_any();
    }
    let key = if key.is_empty() { "\"\"" } else { key };
    field(key.to_owned(), value, hints, depth)
}

fn field(key: String, value: &Value, hints: Option<Hints<'_>>, depth: usize) -> AnyView {
    let count = match value {
        Value::Object(fields) if !fields.is_empty() => counted(fields.len() as u64, "field", "fields"),
        Value::Array(items) if !items.is_empty() => counted(items.len() as u64, "item", "items"),
        _ => return view! {
            <div class="tool-data-pair"><span class="tool-data-key">{key}</span>{scalar(value)}</div>
        }.into_any(),
    };
    let inner = data(value, hints, depth + 1);
    let expanded = depth < 2;
    view! {
        <details class="tool-data-group" open=expanded>
            <summary><span class="tool-data-key">{key}</span><span class="tool-data-count">{count}</span></summary>
            <div class="tool-data-indent">{inner}</div>
        </details>
    }.into_any()
}
