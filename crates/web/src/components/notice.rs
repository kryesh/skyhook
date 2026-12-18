//! A box that tells something in a tone, with what can be done about it; unboxed, the plain
//! line an empty list shows. Its edge stays a hairline in every tone: a box this large
//! carries its tone in its mark and title.

use leptos::prelude::*;

use super::{Action, Icon, IconName, Size, Span, Spans, Tone};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NoticeTone {
    #[default]
    Muted,
    Warn,
    Bad,
}

impl NoticeTone {
    fn name(self) -> &'static str {
        match self {
            Self::Muted => "muted",
            Self::Warn => "warn",
            Self::Bad => "bad",
        }
    }

    fn mark(self) -> Option<(IconName, Tone)> {
        match self {
            Self::Muted => None,
            Self::Warn => Some((IconName::Diamond, Tone::Warn)),
            Self::Bad => Some((IconName::Square, Tone::Bad)),
        }
    }
}

#[component]
pub fn Notice(
    /// Its sentence.
    #[prop(optional, into)]
    spans: Vec<Span>,
    /// Separate facts, one to a line under the title.
    #[prop(optional)]
    lines: Vec<String>,
    #[prop(optional, into)] title: Option<String>,
    #[prop(optional)] tone: NoticeTone,
    #[prop(default = true)] boxed: bool,
    #[prop(optional)] actions: Vec<Action>,
) -> impl IntoView {
    let role = matches!(tone, NoticeTone::Warn | NoticeTone::Bad).then_some("status");
    let class = match boxed {
        true => format!("notice notice-boxed notice-{}", tone.name()),
        false => "notice".to_owned(),
    };
    let mark = boxed.then(|| tone.mark()).flatten();
    view! {
        <div role=role class=class>
            {mark.map(|(icon, tone)| view! { <Icon icon=icon size=10 tone=tone/> })}
            <span class="notice-body">
                {title.map(|title| view! { <span class="notice-title">{title}</span> })}
                {lines.into_iter().map(|line| view! { <span>{line}</span> }).collect_view()}
                {(!spans.is_empty()).then(|| view! { <span><Spans spans=spans/></span> })}
            </span>
            {(!actions.is_empty()).then(|| view! {
                <span class="notice-actions">
                    {actions.into_iter().map(|action| action.button(Size::Row)).collect_view()}
                </span>
            })}
        </div>
    }
}
