//! A text of many lines in the editor: the line naming what it is, the text, and the bar
//! saying what it is written in, how long it is and, where asked, where the cursor stands. Its caller owns the text. The editor
//! is loaded on first use and mounted in a shadow root of its own, which keeps its styles
//! out of the page's; until it has loaded nothing of the text can be changed, and where it
//! does not load the person is told so and may ask for it again. Its text is coloured as it
//! is typed by the client's one highlighter, in the language its caller knows.

use leptos::{html, prelude::*};
use skyhook_display::code::Language;
use wasm_bindgen::{JsCast as _, JsValue, closure::Closure, prelude::wasm_bindgen};

use super::code_block::word;
use super::file_view::FileControls;
use super::{Action, Mark, Notice, NoticeTone, Span, Variant};

#[wasm_bindgen(inline_js = "export function editor() { \
    return import(new URL('../../editor/editor.js', import.meta.url).href); }")]
extern "C" {
    /// The editor's module, which is served beside the client's own.
    #[wasm_bindgen(catch)]
    fn editor() -> Result<js_sys::Promise, JsValue>;
}

/// What the editor tells of the cursor: its line and column.
type Cursor = Closure<dyn FnMut(u32, u32)>;

/// What the editor tells of each change of the text: the text.
type Change = Closure<dyn FnMut(String)>;

/// A change marked in the gutter, lines counted from 1.
#[derive(Clone, Debug, PartialEq)]
pub struct Bar {
    pub line: u32,
    pub mark: Mark,
}

/// What the editor tells as it is scrolled near the text's end.
type End = Closure<dyn FnMut()>;

/// A mounted editor, and what it tells, which lives as long as it does.
struct Mounted {
    handle: JsValue,
    _cursor: Cursor,
    _change: Change,
    _end: Option<End>,
}

impl Mounted {
    /// What the editor's `name` answers `args`, where it answers.
    fn call(&self, name: &str, args: &[JsValue]) -> Option<JsValue> {
        let method = js_sys::Reflect::get(&self.handle, &JsValue::from_str(name)).ok()?;
        let method = method.dyn_into::<js_sys::Function>().ok()?;
        method.apply(&self.handle, &args.iter().collect()).ok()
    }
}

/// Where the editor stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Load {
    Loading,
    Ready,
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

/// The editor's `mount`, once its module is loaded.
async fn mount() -> Option<js_sys::Function> {
    let module = wasm_bindgen_futures::JsFuture::from(editor().ok()?)
        .await
        .ok()?;
    js_sys::Reflect::get(&module, &JsValue::from_str("mount"))
        .ok()?
        .dyn_into()
        .ok()
}

#[component]
pub fn CodeEditor(
    /// The line above the text, naming it.
    #[prop(optional_no_strip)]
    path: Option<String>,
    #[prop(into)] text: Signal<String>,
    /// What the text is written in, which the bar names where the highlighter knows it.
    #[prop(optional_no_strip)]
    language: Option<Language>,
    /// An open file also shows the cursor position and its save controls.
    #[prop(optional)]
    file: Option<FileControls>,
    #[prop(into)] on_change: Callback<String>,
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
    let mounted = StoredValue::new_local(None::<Mounted>);
    let at = RwSignal::new((1u32, 1u32));
    let load = RwSignal::new(Load::Loading);
    let language = StoredValue::new(language);
    // The name of the language the editor reads the text in.
    let named = RwSignal::new(None::<String>);
    let length = Signal::derive(move || text.with(String::len));
    // The text the editor last told, which its caller is not set back to.
    let told = StoredValue::new(None::<String>);
    // An editor gone before its module loaded mounts nothing: the load is its own task.
    let tasks = crate::page::Tasks::here();
    let start = move |element: web_sys::HtmlDivElement| {
        load.set(Load::Loading);
        tasks.spawn(async move {
            let Some(mount) = mount().await else {
                load.set(Load::Failed);
                return;
            };
            let text = text.get_untracked();
            let cursor: Cursor = Closure::new(move |line: u32, column: u32| at.set((line, column)));
            let change: Change = Closure::new(move |next: String| {
                told.set_value(Some(next.clone()));
                on_change.run(next);
            });
            // The editor starts from the text as it is now; what it is set to later reaches
            // it by `set`.
            let end: Option<End> = on_end.map(|on_end| Closure::new(move || on_end.run(())));
            let (word, file) = (language.with_value(|language| language.as_ref().map(word)))
                .unwrap_or((JsValue::UNDEFINED, JsValue::FALSE));
            let args: js_sys::Array = [
                element.into(),
                JsValue::from_str(&text),
                cursor.as_ref().clone(),
                change.as_ref().clone(),
                JsValue::from_bool(readonly.get_untracked()),
                end.as_ref()
                    .map_or(JsValue::UNDEFINED, |end| end.as_ref().clone()),
                word,
                file,
            ]
            .into_iter()
            .collect();
            let Ok(handle) = mount.apply(&JsValue::NULL, &args) else {
                return load.set(Load::Failed);
            };
            let language = js_sys::Reflect::get(&handle, &JsValue::from_str("language"));
            named.set(language.ok().and_then(|language| language.as_string()));
            mounted.set_value(Some(Mounted {
                handle,
                _cursor: cursor,
                _change: change,
                _end: end,
            }));
            load.set(Load::Ready);
        });
    };
    host.on_load(start);
    let ready = Memo::new(move |_| load.get() == Load::Ready);
    Effect::new(move |_| {
        let ready = ready.get();
        if let Some(told) = on_load {
            told.run(ready);
        }
    });
    // What the caller sets the text to that the editor does not hold, such as a revert,
    // once the editor is mounted: the text the editor told is not sent back to it.
    Effect::new(move |_| {
        let next = text.get();
        load.track();
        if told.with_value(|told| told.as_ref() == Some(&next)) {
            return;
        }
        // The editor holds another text now: a later return to what it last told is set too.
        mounted.with_value(|mounted| {
            if let Some(mounted) = mounted {
                mounted.call("set", &[JsValue::from_str(&next)]);
                told.set_value(None);
            }
        });
    });
    // After the text is set, so the line is looked for in the text the editor holds.
    Effect::new(move |_| {
        let (Some(line), true) = (line.get(), ready.get()) else {
            return;
        };
        text.track();
        let went = mounted.with_value(|mounted| {
            let went = mounted.as_ref()?.call("line", &[line.get().into()])?;
            went.as_bool()
        });
        if let Some(told) = on_line {
            told.run(went.unwrap_or(false));
        }
    });
    Effect::new(move |_| {
        let marks = marks.get();
        load.track();
        let marks: js_sys::Array = (marks.into_iter())
            .map(|bar| {
                let tone = JsValue::from_str(bar.mark.tone().mark());
                js_sys::Array::of3(&bar.line.into(), &tone, &bar.mark.words().into())
            })
            .collect();
        mounted.with_value(|mounted| {
            if let Some(mounted) = mounted {
                mounted.call("marks", &[marks.into()]);
            }
        });
    });
    Effect::new(move |_| {
        let readonly = readonly.get();
        load.track();
        mounted.with_value(|mounted| {
            if let Some(mounted) = mounted {
                mounted.call("readonly", &[JsValue::from_bool(readonly)]);
            }
        });
    });
    on_cleanup(move || {
        mounted.with_value(|mounted| {
            if let Some(mounted) = mounted {
                mounted.call("destroy", &[]);
            }
        });
    });
    let retry = Action {
        on_press: Some(Callback::new(move |()| {
            if let Some(element) = host.get_untracked() {
                start(element);
            }
        })),
        ..Action::new("Retry", Variant::Neutral)
    };
    let failed = move || load.get() == Load::Failed;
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
            {move || (load.get() == Load::Ready).then(|| view! {
                <div class="code-editor-status">
                    {move || named.get().map(|language| view! { <span>{language}</span> })}
                    <span>{move || size(length.get())}</span>
                    {file.map(|file| view! {
                        <span>{move || {
                            let (line, column) = at.get();
                            format!("Ln {line}, Col {column}")
                        }}</span>
                        <span class="code-editor-spacer"></span>
                        {file.foot()}
                    })}
                </div>
            })}
        </div>
    }
}
