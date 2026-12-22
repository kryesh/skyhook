//! The caller owns the text. Until CodeMirror mounts in its shadow root the
//! editor is read-only; a failed load can be retried in place.

use std::sync::Arc;

use leptos::{html, prelude::*};
use skyhook_display::code::Language;
use wasm_bindgen::{JsValue, closure::Closure, prelude::wasm_bindgen};

use super::code_block::word;
use super::file_view::FileControls;
use super::{Action, Mark, Notice, NoticeTone, Span, Variant};
use crate::document::Document;

#[wasm_bindgen(inline_js = "export function editor() { \
    return import(new URL('../../editor/editor.js', import.meta.url).href); }")]
extern "C" {
    /// The editor's module, which is served beside the client's own.
    #[wasm_bindgen(catch)]
    async fn editor() -> Result<Editor, JsValue>;

    type Editor;
    #[wasm_bindgen(method, catch)]
    fn mount(
        this: &Editor,
        host: web_sys::HtmlDivElement,
        text: &str,
        cursor: &Cursor,
        change: &Change,
        readonly: bool,
        end: Option<&End>,
        word: &JsValue,
        file: &JsValue,
    ) -> Result<Handle, JsValue>;

    type Handle;
    #[wasm_bindgen(method, getter)]
    fn language(this: &Handle) -> Option<String>;
    #[wasm_bindgen(method)]
    fn set(this: &Handle, insert: &str, append: bool);
    #[wasm_bindgen(method)]
    fn line(this: &Handle, number: u32) -> bool;
    #[wasm_bindgen(method)]
    fn marks(this: &Handle, marks: js_sys::Array);
    #[wasm_bindgen(method)]
    fn readonly(this: &Handle, only: bool);
    #[wasm_bindgen(method)]
    fn destroy(this: &Handle);
}

type Cursor = Closure<dyn FnMut(u32, u32)>;
type Change = Closure<dyn FnMut(usize, usize, String)>;
type End = Closure<dyn FnMut()>;

/// A change marked in the gutter, lines counted from 1.
#[derive(Clone, Debug, PartialEq)]
pub struct Bar {
    pub line: u32,
    pub mark: Mark,
}

enum Load {
    Loading,
    Ready {
        handle: Handle,
        // Keep callbacks alive until the view is destroyed.
        _cursor: Cursor,
        _change: Change,
        _end: Option<End>,
    },
    Failed,
}

/// `bytes` as the bar says it: bytes below a kibibyte, then KiB and MiB to one place.
fn size(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KiB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.0),
    }
}

#[component]
pub fn CodeEditor(
    /// The line above the text, naming it.
    #[prop(optional_no_strip)]
    path: Option<String>,
    #[prop(into)] text: Signal<Arc<String>>,
    /// What the text is written in, which the bar names where the highlighter knows it.
    #[prop(optional_no_strip)]
    language: Option<Language>,
    /// An open file also shows the cursor position and its save controls.
    #[prop(optional)]
    file: Option<FileControls>,
    #[prop(into)] on_change: Callback<Arc<String>>,
    /// Nothing can be typed in it, while this holds.
    #[prop(optional, into)]
    readonly: Signal<bool>,
    /// Told as its text is scrolled near its end.
    #[prop(optional)]
    on_end: Option<Callback<()>>,
    /// The lines barred in the gutter as they differ, counted from 1.
    #[prop(optional, into)]
    marks: Signal<Vec<Bar>>,
    /// What the line naming the text ends with.
    #[prop(optional)]
    head: Option<ChildrenFn>,
    /// Told whether the editor has loaded, each time that changes: until it has, nothing of
    /// the text can be changed.
    #[prop(optional, into)]
    on_load: Option<Callback<bool>>,
    /// A line to put the cursor on and bring into view, counted from 1, once the editor has
    /// loaded: where the text holds it.
    #[prop(optional, into)]
    line: Signal<Option<std::num::NonZeroU32>>,
    /// Told whether the editor went to `line`, once it has loaded and each time the text
    /// moves while `line` is named: it does not where the text does not hold the line.
    #[prop(optional)]
    on_line: Option<Callback<bool>>,
) -> impl IntoView {
    let host = NodeRef::<html::Div>::new();
    let at = RwSignal::new((1u32, 1u32));
    let load = RwSignal::new_local(Load::Loading);
    let language = StoredValue::new(language);
    let document = StoredValue::new(Document::default());
    // An editor gone before its module loaded mounts nothing: the load is its own task.
    let tasks = crate::page::Tasks::here();
    let start = move |element: web_sys::HtmlDivElement| {
        load.set(Load::Loading);
        tasks.spawn(async move {
            let Ok(editor) = editor().await else {
                load.set(Load::Failed);
                return;
            };
            let text = text.get_untracked();
            document.write_value().set(text.clone());
            let cursor: Cursor = Closure::new(move |line: u32, column: u32| at.set((line, column)));
            let change: Change = Closure::new(move |from, removed, insert| {
                let next = document.write_value().edit(from, removed, insert);
                on_change.run(next);
            });
            let end: Option<End> = on_end.map(|on_end| Closure::new(move || on_end.run(())));
            let (word, file) = (language.with_value(|language| language.as_ref().map(word)))
                .unwrap_or((JsValue::UNDEFINED, JsValue::FALSE));
            let Ok(handle) = editor.mount(
                element,
                &text,
                &cursor,
                &change,
                readonly.get_untracked(),
                end.as_ref(),
                &word,
                &file,
            ) else {
                return load.set(Load::Failed);
            };
            load.set(Load::Ready {
                handle,
                _cursor: cursor,
                _change: change,
                _end: end,
            });
        });
    };
    host.on_load(start);
    if let Some(told) = on_load {
        let ready = Memo::new(move |_| matches!(*load.read(), Load::Ready { .. }));
        Effect::new(move |_| told.run(ready.get()));
    }
    // External updates only: never echo a typed edit back into CodeMirror.
    Effect::new(move |_| {
        if let Load::Ready { handle, .. } = &*load.read()
            && let Some((insert, append)) = document.write_value().set(text.get())
        {
            handle.set(insert, append);
        }
    });
    // After the text is set, so the line is looked for in the text the editor holds.
    Effect::new(move |_| {
        if let Load::Ready { handle, .. } = &*load.read()
            && let Some(line) = line.get()
        {
            text.track();
            let went = handle.line(line.get());
            if let Some(told) = on_line {
                told.run(went);
            }
        }
    });
    Effect::new(move |_| {
        if let Load::Ready { handle, .. } = &*load.read() {
            handle.marks(
                marks
                    .get()
                    .into_iter()
                    .map(|bar| {
                        let tone = JsValue::from_str(bar.mark.tone().mark());
                        js_sys::Array::of3(&bar.line.into(), &tone, &bar.mark.words().into())
                    })
                    .collect(),
            );
        }
    });
    Effect::new(move |_| {
        if let Load::Ready { handle, .. } = &*load.read() {
            handle.readonly(readonly.get());
        }
    });
    on_cleanup(move || {
        if let Load::Ready { handle, .. } = &*load.read_untracked() {
            handle.destroy();
        }
    });
    let retry = Action {
        on_press: Some(Callback::new(move |()| {
            if let Some(element) = host.get_untracked() {
                start(element);
            }
        })),
        ..Action::new("Retry", Variant::Neutral)
    };
    let failed = move || matches!(*load.read(), Load::Failed);
    view! {
        {file.map(FileControls::notice)}
        <div class="code-editor" class:code-editor-failed=failed on:keydown=move |event| {
            if let Some(file) = file {
                file.shortcut(event);
            }
        }>
            {(path.is_some() || head.is_some()).then(|| view! {
                <div class="code-editor-path">
                    <span class="code-editor-path-name">{path.clone()}</span>
                    {head.clone().map(|head| view! { <span class="code-editor-spacer"></span>{head()} })}
                </div>
            })}
            <div node_ref=host class="code-editor-text"></div>
            {move || failed().then(|| view! {
                <Notice tone=NoticeTone::Bad spans=vec![Span::new("The editor did not load.")] actions=vec![retry.clone()]/>
            })}
            {move || {
                let Load::Ready { handle, .. } = &*load.read() else { return None };
                Some(view! {
                    <div class="code-editor-status">
                        {handle.language().map(|language| view! { <span>{language}</span> })}
                        <span>{move || text.with(|text| size(text.len()))}</span>
                        {file.map(|file| view! {
                            <span>{move || {
                                let (line, column) = at.get();
                                format!("Ln {line}, Col {column}")
                            }}</span>
                            <span class="code-editor-spacer"></span>
                            {file.foot()}
                        })}
                    </div>
                })
            }}
        </div>
    }
}
