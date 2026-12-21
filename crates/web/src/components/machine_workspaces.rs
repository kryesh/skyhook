//! The selected peer's workspaces with their sessions, newest first. Filtering searches
//! both paths and titles and shows all matching sessions, including older ones.

use crate::listing::{Line, SESSIONS, host::held};
use leptos::prelude::*;

use super::{
    Button, Disclosure, DisclosureStyle, Field, IconName, Meta, SessionRow, Size, Span, Spans,
    Tone, Variant,
    session_row::{Density, keyed},
};

/// A directory of a host and the sessions in it.
#[derive(Clone, Debug, PartialEq)]
pub struct Workspace {
    pub path: String,
    pub label: String,
    /// Where a new session in it starts, where one can.
    pub href: Option<String>,
    pub lines: Vec<Line>,
}

impl Workspace {
    /// Keep the path visible even when two directories have the same name.
    pub fn launch(&self) -> Option<(String, String)> {
        let href = self.href.clone()?;
        let label = if self.label == self.path {
            self.label.clone()
        } else {
            format!("{} — {}", self.label, self.path)
        };
        Some((label, href))
    }
}

const RECENT: usize = 4;

#[component]
pub fn MachineWorkspaces(
    #[prop(into)] workspaces: Signal<Vec<Workspace>>,
    #[prop(into)] now: Signal<i64>,
) -> impl IntoView {
    let search = RwSignal::new(String::new());
    let sought = Memo::new(move |_| search.with(|search| search.trim().to_lowercase()));
    let filtering = Memo::new(move |_| !sought.with(String::is_empty));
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
                let launch = Memo::new(move |_| workspace.with(Workspace::launch));
                // A matching workspace shows even when empty. Otherwise keep just
                // the matching indices, not a second copy of its sessions.
                let matches = Memo::new(move |_| {
                    let query = sought.read();
                    workspace.with(|workspace| {
                        if query.is_empty()
                            || workspace.path.to_lowercase().contains(&*query)
                            || workspace.label.to_lowercase().contains(&*query)
                        {
                            return None;
                        }
                        Some(workspace.lines.iter().enumerate().filter_map(|(at, line)| {
                            line.title.to_lowercase().contains(&*query).then_some(at)
                        }).collect::<Vec<_>>())
                    })
                });
                let count = Memo::new(move |_| matches.with(|matches| match matches {
                    Some(matches) => matches.len(),
                    None => workspace.with(|workspace| workspace.lines.len()),
                }));
                let visible = RwSignal::new(true);
                let filtered = RwSignal::new(true);
                let more = RwSignal::new(false);
                let folding = move || if filtering.get() { filtered } else { visible };
                let open = Signal::derive(move || folding().get());
                let lines = Signal::derive(move || {
                    if !open.get() { return Vec::new(); }
                    workspace.with(|workspace| {
                        let lines = &workspace.lines;
                        match matches.read().as_ref() {
                            Some(indices) => indices.iter().map(|&at| lines[at].clone()).collect(),
                            None if more.get() || filtering.get() => lines.clone(),
                            None => lines.iter().take(RECENT).cloned().collect(),
                        }
                    })
                });
                let rows = keyed(lines, move |line| view! { <SessionRow line now density=Density::Compact meta=Meta::State/> });
                let summary = Memo::new(move |_| workspace.with(|workspace| {
                    let mut spans = vec![Span::new(&workspace.label).strong()];
                    if workspace.label != workspace.path {
                        spans.push(Span::new(format!("  {}", workspace.path)).mono().tone(Tone::Muted));
                    }
                    spans
                }));
                let label = Signal::derive(move || if more.get() {
                    "Show fewer".to_owned()
                } else {
                    let n = count.get().saturating_sub(RECENT);
                    format!("Show {n} older {}", if n == 1 { "session" } else { "sessions" })
                });
                let hidden = move || matches.with(|indices| indices.as_ref().is_some_and(Vec::is_empty));
                let populated = move || workspace.with(|workspace| !workspace.lines.is_empty());
                view! {
                    <article class="machine-workspaces-workspace" hidden=hidden>
                        <header class="machine-workspaces-head" title=path>
                            <Show when=populated fallback=move || view! {
                                <span class="disclosure-summary"><Spans spans=summary/></span>
                                <span class="disclosure-meta">{held(0)}</span>
                            }>
                                <Disclosure open summary style=DisclosureStyle::Toolbar
                                    meta=Signal::derive(move || vec![Span::new(held(count.get() as u32))])
                                    on_toggle=move |next| untrack(folding).set(next)/>
                            </Show>
                            {move || launch.get().map(|(name, href)| view! {
                                <Button label=format!("{} in {name}", SESSIONS.create.label) icon_only=true icon=IconName::Plus variant=Variant::Ghost size=Size::Toolbar href=Some(Signal::from(href))/>
                            })}
                        </header>
                        {rows}
                        {move || (open.get() && !filtering.get() && count.get() > RECENT).then(|| view! {
                            <Button label=label size=Size::Row variant=Variant::Ghost on_press=move |()| more.update(bool::toggle)/>
                        })}
                    </article>
                }
            }
        </For>
    };
    view! {
        <section class="machine-workspaces">
            <div class="machine-workspaces-title">
                <h3>"Workspaces "<span>{move || paths.with(Vec::len)}</span></h3>
                <Field input_type="search" value=search placeholder="Filter workspaces or sessions" size=Size::Toolbar on_change=move |next| search.set(next)/>
            </div>
            {groups}
            <p class="machine-workspaces-empty">
                {move || if filtering.get() { "No matching workspaces or sessions" } else { "No workspaces on this host" }}
            </p>
        </section>
    }
}
