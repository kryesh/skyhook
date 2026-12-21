//! Recent chats, with the last activity time beside each title.

use leptos::prelude::*;

use crate::listing::Line;

use super::{Density, Meta, SectionLabel, SessionRow, session_row::keyed};

#[component]
pub fn SessionSection(
    #[prop(into)] lines: Signal<Vec<Line>>,
    #[prop(into)] now: Signal<i64>,
) -> impl IntoView {
    let rows = keyed(lines, move |line| {
        view! { <SessionRow line now density=Density::Compact meta=Meta::When/> }
    });
    view! {
        <section aria-labelledby="session-section-recent" class="session-section">
            <SectionLabel text="Recent" id="session-section-recent"/>
            {rows}
        </section>
    }
}
