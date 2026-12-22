//! Lines of code or output in the mono face, each run in its tone; a diff's lines on their
//! mark's ground. Unwrapped, every line is as wide as the longest, so a line's ground runs
//! the full width when the block scrolls. Code in a language is coloured by the client's one
//! highlighter, whose module and each language's grammar load the first time code needs
//! them: until then the code is plain, and colouring it moves nothing.

use std::{cell::RefCell, collections::HashMap, sync::Arc};

use leptos::{html, prelude::*, tachys::view::Mountable};
use skyhook_display::code::Language;
use wasm_bindgen::{JsValue, prelude::wasm_bindgen};
use wasm_bindgen_futures::spawn_local;

use super::{CopyButton, Span, Tone};

#[wasm_bindgen(inline_js = "export function highlighter() { \
    return import(new URL('../../editor/highlight.js', import.meta.url).href); }")]
extern "C" {
    /// The highlighter's module, which is served beside the client's own.
    #[wasm_bindgen(catch)]
    async fn highlighter() -> Result<Highlighter, JsValue>;

    type Highlighter;
    #[wasm_bindgen(method, getter)]
    fn tones(this: &Highlighter) -> js_sys::Array;
    #[wasm_bindgen(method)]
    fn described(this: &Highlighter, word: &JsValue, file: &JsValue) -> Option<Grammar>;
    #[wasm_bindgen(method, catch)]
    fn runs(
        this: &Highlighter,
        text: &str,
        support: &JsValue,
        block: Option<&js_sys::Object>,
    ) -> Result<Vec<u32>, JsValue>;

    type Grammar;
    #[wasm_bindgen(method, getter)]
    fn name(this: &Grammar) -> String;
    #[wasm_bindgen(method, getter)]
    fn support(this: &Grammar) -> Option<JsValue>;
    #[wasm_bindgen(method, catch)]
    async fn load(this: &Grammar) -> Result<JsValue, JsValue>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineMark {
    Added,
    Removed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CodeLine {
    pub spans: Vec<Span>,
    pub mark: Option<LineMark>,
}

/// What a code block shows.
#[derive(Clone, Debug)]
pub enum Code {
    /// A text, in its language where its holder knows one, each line on `mark`'s ground
    /// where one is given.
    Text {
        text: String,
        language: Option<Language>,
        mark: Option<LineMark>,
    },
    /// A fence whose language stays the same as the text streams in.
    Growing {
        text: Memo<String>,
        language: Language,
    },
    /// Lines whose holder gives each run its tone, its code's coloured by [`coloured`].
    Lines(Vec<CodeLine>),
}

impl From<Vec<CodeLine>> for Code {
    fn from(lines: Vec<CodeLine>) -> Self {
        Self::Lines(lines)
    }
}

thread_local! {
    // The first language asks for the module. It wakes all initial readers once; after
    // that only readers waiting on the same CodeMirror description wake together.
    static MODULE: ArcRwSignal<Option<(Highlighter, Arc<[Tone]>)>> = {
        spawn_local(async {
            if let Ok(module) = highlighter().await {
                let tones = module.tones().iter()
                    .map(|name| tone(&name.as_string().unwrap_or_default()))
                    .collect();
                MODULE.with(|loaded| loaded.set(Some((module, tones))));
            }
        });
        ArcRwSignal::new(None)
    };
    static WAITING: RefCell<HashMap<String, ArcTrigger>> = RefCell::default();
}

impl Grammar {
    fn request(self) -> ArcTrigger {
        let ready = ArcTrigger::new();
        let notify = ready.clone();
        spawn_local(async move {
            if self.load().await.is_ok() {
                notify.notify();
            }
        });
        ready
    }
}

/// The tone of the colour token `name` names, as [`Tone::ink`] draws it.
fn tone(name: &str) -> Tone {
    use Tone::*;
    let token = format!("var(--sk-{name})");
    let tones = [
        Normal, Second, Muted, Accent, Info, Good, Warn, Caution, Bad,
    ];
    (tones.into_iter())
        .find(|tone| tone.ink() == token)
        .unwrap_or_default()
}

/// What the highlighter's module and the editor take of `language`: a word, and whether it
/// names a file.
pub(super) fn word(language: &Language) -> (JsValue, JsValue) {
    match language {
        Language::Named(name) => (JsValue::from_str(name), JsValue::FALSE),
        Language::File(name) => (JsValue::from_str(name), JsValue::TRUE),
    }
}

/// The lines of `text` in their language's colours, plain until its grammar has loaded.
pub fn coloured(text: &str, language: Option<&Language>) -> Vec<Vec<Span>> {
    highlight(text, language, None).1.collect()
}

fn highlight(
    text: &str,
    language: Option<&Language>,
    block: Option<&js_sys::Object>,
) -> (usize, impl Iterator<Item = Vec<Span>>) {
    let toned = language.and_then(|language| {
        MODULE.with(|loaded| {
            let ready = loaded.read_untracked();
            let Some((module, tones)) = ready.as_ref() else {
                loaded.track();
                return None;
            };
            let (word, file) = word(language);
            let grammar = module.described(&word, &file)?;
            let Some(support) = grammar.support() else {
                WAITING.with_borrow_mut(|waiting| {
                    waiting
                        .entry(grammar.name())
                        .or_insert_with(|| grammar.request())
                        .track();
                });
                return None;
            };
            let runs = module.runs(text, &support, block).ok()?;
            Some((runs, tones.clone()))
        })
    });
    let (runs, tones) = toned.unwrap_or_default();
    crate::highlight::lines(text, runs, move |at, run| {
        let tone = at.and_then(|at| tones.get(at as usize).copied());
        Span::new(run).tone(tone.unwrap_or_default())
    })
}

fn row(CodeLine { spans, mark }: CodeLine) -> impl IntoView {
    let mark = match mark {
        Some(LineMark::Added) => "code-block-line code-block-added",
        Some(LineMark::Removed) => "code-block-line code-block-removed",
        None => "code-block-line",
    };
    view! {
        <div class=mark>
            {spans
                .into_iter()
                .map(|span| view! {
                    <span style:color=span.tone.ink()>
                        {span.text}
                    </span>
                })
                .collect_view()}
        </div>
    }
}

// Reconcile just the changed suffix by position, keeping the rendered state (and
// any selection) of lines the grammar still colours the same way.
fn growing(host: NodeRef<html::Div>, text: Memo<String>, language: Language) -> impl IntoView {
    let block = js_sys::Object::new();
    let rows = StoredValue::new_local(Vec::new());
    move || {
        let Some(host) = host.get() else { return };
        let text = text.read();
        let (mut at, lines) = highlight(&text, Some(&language), Some(&block));
        let mut rows = rows.write_value();
        for spans in lines {
            let line = row(CodeLine { spans, mark: None });
            if let Some(state) = rows.get_mut(at) {
                line.rebuild(state);
            } else {
                let mut state = line.build();
                state.mount(&host, None);
                rows.push(state);
            }
            at += 1;
        }
        for mut state in rows.drain(at..) {
            state.unmount();
        }
    }
}

#[component]
pub fn CodeBlock(
    #[prop(into)] code: Code,
    /// On the page's own ground, without the code surface or its padding.
    #[prop(optional)]
    plain: bool,
    #[prop(optional)] wrap: bool,
) -> impl IntoView {
    let lines = html::div()
        .class("code-block-lines")
        .class(("code-block-wrap", wrap));
    let (text, lines) = match code {
        Code::Text {
            text,
            language,
            mark,
        } => {
            let text = Signal::stored(text);
            let rows = move || {
                let text = text.read();
                highlight(&text, language.as_ref(), None)
                    .1
                    .map(|spans| row(CodeLine { spans, mark }))
                    .collect_view()
            };
            (Some(text), lines.child(rows).into_any())
        }
        Code::Growing { text, language } => {
            let host = NodeRef::new();
            let lines = lines.node_ref(host).child(growing(host, text, language));
            (Some(text.into()), lines.into_any())
        }
        Code::Lines(rows) => {
            let rows = rows.into_iter().map(row).collect_view();
            (None, lines.child(rows).into_any())
        }
    };
    view! {
        <div class="code-block">
            <div class="code-block-box" class:code-block-plain=plain>
                {lines}
            </div>
            {text.map(|text| view! { <span class="code-block-copy"><CopyButton text=text tip="Copy code"/></span> })}
        </div>
    }
}
