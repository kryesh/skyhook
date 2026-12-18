//! A session's row in a list: its state's mark, its title, its product's badge and its
//! state in words, or when it was last active; in the rail its line under its title, in a
//! compact list all on one line, each ruled off from the one above. A list of them keeps
//! each row's element by its session, and draws a row again only as its own line changes;
//! what is said of the time is read where it is drawn.

use leptos::{either::EitherOf3, prelude::*};

use crate::listing::{Line, Standing};

use super::{Glyph, Icon, IconName, ProductBadge, StateGlyph, Tone};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Density {
    /// Two lines, as the rail lists them.
    #[default]
    Rail,
    /// One line, ruled off from the one above, as a page lists them.
    Compact,
    /// Two lines at a touch's height, ruled off from the one above, when it was last
    /// active at its end and where it leads after that, as a phone lists them.
    Phone,
}

/// What a row says beside its title.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Meta {
    #[default]
    State,
    When,
}

/// The mark of a row's standing.
pub fn glyph(standing: Standing) -> Glyph {
    match standing {
        Standing::NeedsYou => Glyph::Needs,
        Standing::Working => Glyph::Working,
        Standing::Failed => Glyph::Failed,
        Standing::Stopped => Glyph::Cancelled,
        Standing::Idle => Glyph::Idle,
        Standing::Waiting => Glyph::Waiting,
    }
}

/// The class that inks a standing's words.
fn ink(standing: Standing) -> &'static str {
    match standing {
        Standing::NeedsYou => "session-row-needs",
        Standing::Working => "session-row-working",
        Standing::Failed => "session-row-failed",
        Standing::Stopped => "session-row-stopped",
        Standing::Idle => "session-row-idle",
        Standing::Waiting => "session-row-waiting",
    }
}

#[component]
pub fn SessionRow(
    #[prop(into)] line: Signal<Line>,
    /// The time what it says of the time is said at, in epoch milliseconds.
    #[prop(into)]
    now: Signal<i64>,
    #[prop(optional)] density: Density,
    #[prop(optional)] meta: Meta,
    #[prop(optional, into)] current: Signal<bool>,
) -> impl IntoView {
    let by_state = meta == Meta::State;
    let title = Memo::new(move |_| line.with(|line| line.title.clone()));
    let href = Memo::new(move |_| line.with(|line| line.detail.to_string()));
    let shown = Memo::new(move |_| line.with(|line| line.shown.clone()));
    let words = Memo::new(move |_| shown.with(|shown| shown.words(now.get())));
    let when = Memo::new(move |_| shown.with(|shown| shown.when(now.get())));
    let short = Memo::new(move |_| shown.with(|shown| shown.short(now.get())));
    let answer = Memo::new(move |_| line.with(|line| line.answer().map(str::to_owned)));
    let standing = Memo::new(move |_| shown.with(|shown| shown.standing));
    let badge = Memo::new(move |_| line.with(|line| line.badge.clone()));
    let mark = move || {
        by_state.then(
            || view! { <StateGlyph glyph=Signal::derive(move || glyph(standing.get())) size=10/> },
        )
    };
    let badge = move || {
        badge
            .get()
            .filter(|_| by_state)
            .map(|badge| view! { <ProductBadge badge/> })
    };
    let class = move || {
        let density = match density {
            Density::Rail => "session-row session-row-rail",
            Density::Compact => "session-row session-row-compact",
            Density::Phone => "session-row session-row-phone",
        };
        let current = if current.get() {
            " session-row-current"
        } else {
            ""
        };
        format!("{density} {}{current}", ink(standing.get()))
    };
    let row = match density {
        Density::Rail => EitherOf3::A(view! {
            <span class="session-row-mark">{mark}</span>
            <span class="session-row-lines">
                <span class="session-row-title">{title}</span>
                <span class="session-row-line">
                    {badge}
                    <span class="session-row-meta">{move || if by_state { words.get() } else { when.get() }}</span>
                </span>
            </span>
        }),
        Density::Compact => EitherOf3::B(view! {
            {mark}
            <span class="session-row-title">{title}</span>
            {badge}
            <span class="session-row-gap"></span>
            {by_state.then(|| view! { <span class="session-row-words">{words}</span> })}
            <span class="session-row-when">{when}</span>
        }),
        Density::Phone => EitherOf3::C(view! {
            <StateGlyph glyph=Signal::derive(move || glyph(standing.get())) size=11/>
            <span class="session-row-lines">
                <span class="session-row-title">{title}</span>
                <span class="session-row-line">
                    {badge}
                    {move || match answer.get() {
                        Some(answer) => view! { <span class="session-row-meta session-row-answer">{answer}</span> }.into_any(),
                        None => view! { <span class="session-row-meta session-row-words">{words}</span> }.into_any(),
                    }}
                </span>
            </span>
            <span class="session-row-short">{short}</span>
            <Icon icon=IconName::ChevronRight size=10 tone=Tone::Muted/>
        }),
    };
    view! {
        <a
            href=href
            aria-current=move || current.get().then_some("page")
            data-sk-hover=move || (!current.get()).to_string()
            class=class
        >
            {row}
        </a>
    }
}

/// `lines` as rows each drawn once for as long as its session is listed, from its own
/// line, which changes only as that session's does.
pub fn keyed<V: IntoView + 'static>(
    lines: Signal<Vec<Line>>,
    draw: impl Fn(Signal<Line>) -> V + Clone + Send + Sync + 'static,
) -> impl IntoView {
    let drawn = super::data_table::drawings(lines, |line| line.detail.id, Line::eq);
    let keys = Memo::new(move |_| drawn.with(|rows| rows.keys().copied().collect::<Vec<_>>()));
    view! {
        <For each=move || keys.get() key=Clone::clone let:session>
            {
                let line = drawn.with_untracked(|rows| rows[&session].clone());
                draw(RwSignal::from(line).into())
            }
        </For>
    }
}
