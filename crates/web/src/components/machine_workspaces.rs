//! A host's workspaces: each directory with the sessions there, and, where a session can
//! start on the host, a new session in it or in a directory not yet used.

use crate::listing::Line;
use leptos::prelude::*;

use super::{
    Button, Field, Level, Meta, PageHeader, SessionRow, Size, Variant,
    session_row::{Density, keyed},
};

/// A directory of a host and the sessions in it.
#[derive(Clone, Debug, PartialEq)]
pub struct Workspace {
    pub path: String,
    /// Where a new session in it starts, where one can.
    pub href: Option<String>,
    pub lines: Vec<Line>,
}

#[component]
pub fn MachineWorkspaces(
    #[prop(into)] workspaces: Signal<Vec<Workspace>>,
    /// Whether a new session can start on the host.
    #[prop(into)]
    starts: Signal<bool>,
    /// The directory typed for a new session.
    #[prop(into)]
    another: Signal<String>,
    /// The time what the rows say of the time is said at.
    #[prop(into)]
    now: Signal<i64>,
    #[prop(into)] on_another: Callback<String>,
    #[prop(into)] on_continue: Callback<()>,
) -> impl IntoView {
    let drawn = super::data_table::drawings(
        workspaces,
        |workspace| workspace.path.clone(),
        Workspace::eq,
    );
    let paths = Memo::new(move |_| drawn.with(|rows| rows.keys().cloned().collect::<Vec<_>>()));
    let groups = view! {
        <For each=move || paths.get() key=Clone::clone let:path>
            {
                let workspace = drawn.with_untracked(|rows| RwSignal::from(rows[&path].clone()));
                let href = Memo::new(move |_| workspace.with(|workspace| workspace.href.clone()));
                let lines = Signal::derive(move || workspace.with(|workspace| workspace.lines.clone()));
                let rows = keyed(lines, move |line| view! { <SessionRow line now density=Density::Compact meta=Meta::State/> });
                view! {
                    <article class="machine-workspaces-workspace">
                        <header class="machine-workspaces-head">
                            <span class="machine-workspaces-path">{path}</span>
                            {move || href.get().map(|href| view! {
                                <Button label="New session here" variant=Variant::Neutral size=Size::Row href=Some(Signal::from(href))/>
                            })}
                        </header>
                        {rows}
                    </article>
                }
            }
        </For>
    };
    let empty = Signal::derive(move || another.with(|another| another.trim().is_empty()));
    view! {
        <div class="machine-workspaces">
            <div class="machine-workspaces-list">
                <PageHeader level=Level::Section title="Workspaces"/>
                {groups}
            </div>
            {move || starts.get().then(|| view! {
                <form class="machine-workspaces-another" on:submit=move |event| {
                    event.prevent_default();
                    on_continue.run(());
                }>
                    <span class="machine-workspaces-field">
                        <Field
                            label="Other directory"
                            id="machine-workspaces-another"
                            value=another
                            placeholder="Relative or absolute path"
                            mono=true
                            on_change=on_another
                        />
                    </span>
                    <Button label="Continue" variant=Variant::Neutral submit=true disabled=empty/>
                </form>
            })}
        </div>
    }
}
