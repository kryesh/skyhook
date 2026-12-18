//! A state as a mark and its word, shape first and colour second, never colour alone: a
//! session's, an entry's or a host's. The word stands beside the mark, or names it.

use leptos::prelude::*;

use super::{Icon, IconName, Tone};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Glyph {
    #[default]
    Working,
    Needs,
    Failed,
    Idle,
    Done,
    Incomplete,
    Paused,
    Waiting,
    Pending,
    Cancelled,
    /// A host connected.
    Online,
    Offline,
    /// A host whose daemon is of another version.
    Outdated,
}

/// How a state is drawn: its shape, the tone of the mark and of its word, and the word.
struct Look {
    shape: IconName,
    mark: Tone,
    ink: Tone,
    word: &'static str,
}

impl Glyph {
    fn look(self) -> Look {
        let (shape, mark, ink, word) = match self {
            Self::Working => (IconName::Arc, Tone::Accent, Tone::Accent, "Working"),
            Self::Needs => (IconName::Diamond, Tone::Warn, Tone::Warn, "Needs you"),
            Self::Failed => (IconName::Square, Tone::Bad, Tone::Bad, "Failed"),
            Self::Idle => (IconName::Ring, Tone::Muted, Tone::Muted, "Idle"),
            Self::Done => (IconName::Check, Tone::Good, Tone::Second, "Done"),
            Self::Incomplete => (IconName::Triangle, Tone::Warn, Tone::Warn, "Incomplete"),
            Self::Paused => (IconName::Bars, Tone::Caution, Tone::Second, "Paused"),
            Self::Waiting => (IconName::RingDashed, Tone::Second, Tone::Second, "Waiting"),
            Self::Pending => (IconName::Ring, Tone::Muted, Tone::Muted, "Pending"),
            Self::Cancelled => (IconName::RingSlash, Tone::Muted, Tone::Muted, "Cancelled"),
            Self::Online => (IconName::Dot, Tone::Good, Tone::Second, "Online"),
            Self::Offline => (IconName::Ring, Tone::Muted, Tone::Muted, "Offline"),
            Self::Outdated => (
                IconName::Triangle,
                Tone::Caution,
                Tone::Caution,
                "Out of date",
            ),
        };
        Look {
            shape,
            mark,
            ink,
            word,
        }
    }

    /// A host's state, drawn in a host's caption, its mark in a box of its own size.
    pub fn host(self) -> bool {
        matches!(self, Self::Online | Self::Offline | Self::Outdated)
    }
}

#[component]
pub fn StateGlyph(
    #[prop(into)] glyph: Signal<Glyph>,
    #[prop(default = 12)] size: u32,
    /// Words beside the mark, in place of the state's own.
    #[prop(optional, into)]
    text: MaybeProp<String>,
    /// The state's own word beside the mark, where no words are given.
    #[prop(optional)]
    word: bool,
) -> impl IntoView {
    let shown = move || match text.get().filter(|text| !text.is_empty()) {
        Some(text) => Some(text),
        None => word.then(|| glyph.get().look().word.to_owned()),
    };
    let ink = move || {
        if shown().is_some() {
            glyph.get().look().ink.ink()
        } else {
            "inherit"
        }
    };
    view! {
        <span class="state-glyph" class:state-glyph-host=move || glyph.get().host() style:color=ink>
            {move || {
                let glyph = glyph.get();
                let look = glyph.look();
                // The online dot is solid, so it is drawn smaller to weigh the same as the
                // ring and the triangle; a host's mark keeps its box.
                let mark = match glyph {
                    Glyph::Online => (f64::from(size) * 0.67).round() as u32,
                    _ => size,
                };
                view! {
                    <span class="state-glyph-mark" class:state-glyph-working=glyph == Glyph::Working style:width=glyph.host().then(|| format!("{size}px"))>
                        <Icon icon=look.shape size=mark tone=look.mark/>
                    </span>
                }
            }}
            {move || shown().map(|text| view! { <span class="state-glyph-text">{text}</span> })}
        </span>
    }
}
