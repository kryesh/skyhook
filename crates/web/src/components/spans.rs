//! Words in a line, each run in its own tone and face, including downloads
//! and times. A time still running counts up as it runs.

use crate::conversation::Time;
use leptos::{either::Either, prelude::*};
use skyhook_display::words;

use super::Tone;

/// A run of words.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Span {
    pub text: Text,
    pub tone: Tone,
    pub mono: bool,
    pub strong: bool,
    pub download: Option<String>,
    /// Left out on a narrow screen.
    pub wide: bool,
}

/// What a span reads: words, or how long something took or has been running.
#[derive(Clone, Debug, PartialEq)]
pub enum Text {
    Words(String),
    Time(Time),
}

impl Default for Text {
    fn default() -> Self {
        Self::Words(String::new())
    }
}

impl IntoRender for Text {
    type Output = AnyView;

    fn into_render(self) -> AnyView {
        match self {
            Self::Words(words) => words.into_any(),
            Self::Time(time) => view! { <Elapsed time/> }.into_any(),
        }
    }
}

impl Span {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: Text::Words(text.into()),
            ..Self::default()
        }
    }

    pub fn time(time: Time) -> Self {
        Self {
            text: Text::Time(time),
            ..Self::default()
        }
    }

    pub fn tone(self, tone: Tone) -> Self {
        Self { tone, ..self }
    }

    pub fn mono(self) -> Self {
        Self { mono: true, ..self }
    }

    pub fn strong(self) -> Self {
        Self {
            strong: true,
            ..self
        }
    }
}

impl From<&str> for Span {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}

impl From<String> for Span {
    fn from(text: String) -> Self {
        Self::new(text)
    }
}

#[component]
pub fn Spans(#[prop(into)] spans: Signal<Vec<Span>>) -> impl IntoView {
    move || {
        spans
            .get()
            .into_iter()
            .map(|span| {
                let Span {
                    text,
                    tone,
                    mono,
                    strong,
                    download,
                    wide,
                } = span;
                match download {
                    Some(href) => Either::Left(view! {
                        <a
                            href=href
                            download=""
                            class="spans-link"
                            class:spans-mono=mono
                            class:spans-strong=strong
                            class:spans-wide=wide
                        >
                            {text}
                        </a>
                    }),
                    None => Either::Right(view! {
                        <span
                            style:color=tone.ink()
                            class:spans-mono=mono
                            class:spans-strong=strong
                            class:spans-wide=wide
                        >
                            {text}
                        </span>
                    }),
                }
            })
            .collect_view()
    }
}

/// How long something took, or how long it has been running, counting up as it runs.
#[component]
pub fn Elapsed(time: Time) -> impl IntoView {
    match time {
        Time::Took(ms) => Either::Left(words::duration(ms)),
        Time::Since(since) => {
            let now = expect_context::<crate::live::Running>().now();
            Either::Right(move || words::duration(now.get() - since))
        }
    }
}
