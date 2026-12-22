//! The watched agent's conversation, requests or jobs. The root has a message
//! box; a child has a way back to the root.

use std::collections::{BTreeMap, HashMap};

use leptos::{html, prelude::*};
use skyhook_display::Shelter;
use skyhook_display::config::row::Named;
use skyhook_display::config::skill::TheirSkills;

use crate::components::{
    Button, Glyph, IconName, Kept, Notice, NoticeTone, Opened, Size, Standing, Transcript, Variant,
};
use crate::conversation::chat::Cards;
use crate::conversation::composer::usage;
use crate::conversation::tools::RowKey;
use crate::conversation::{Drawn, Failure, Items, Key, Under, standing};
use crate::live::{self, Configuring};
use crate::pages::shell::{Compose, Held, Navigation};
use skyhook_display::identity::AgentId;
use skyhook_display::session::RecordSeq;

use super::agents::ContextRing;
use super::asks::InlineAsks;
use super::composer::SessionComposer;
use super::jobs::JobsView;
use super::output::{ToolDetails, attachment};
use super::requests::RequestsView;
use super::{AgentTab, Phase, Shown, Side};

/// How near its end, in pixels, a reader's scroll counts as at it.
const NEAR: i32 = 24;

#[derive(Default)]
struct Place {
    chosen: HashMap<Key, bool>,
    rows: Vec<RowKey>,
    /// Offset in the pages kept for this agent. None follows its latest item.
    top: Option<i32>,
}

/// Keep a signal per range, including across page reads that move it in the list.
#[derive(Default)]
struct Ranges {
    rows: BTreeMap<RecordSeq, ArcRwSignal<Items>>,
    unauthenticated: bool,
}

impl Ranges {
    fn apply(&mut self, changes: crate::conversation::Changes) -> bool {
        let count = self.rows.len();
        let changed = changes.replace
            || !changes.removed.is_empty()
            || self.unauthenticated != changes.unauthenticated;
        for key in changes.removed {
            self.rows.remove(&key);
        }
        self.unauthenticated = changes.unauthenticated;
        let old = if changes.replace {
            std::mem::take(&mut self.rows)
        } else {
            BTreeMap::new()
        };
        for (key, patch) in changes.ranges {
            if let Some(row) = self.rows.get(&key).or_else(|| old.get(&key)) {
                row.maybe_update(|held| patch.apply(held));
                if changes.replace {
                    self.rows.insert(key, row.clone());
                }
            } else {
                self.rows.insert(key, ArcRwSignal::new(patch.into_items()));
            }
        }
        changed || count != self.rows.len()
    }
}

#[component]
pub fn AgentPane() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let narrow = Signal::derive(move || shown.mode.narrow());
    let live = shown.live;
    let tab = shown.bench.tab;
    let child = shown.child;
    let warnings = Memo::new(move |_| {
        if child.get().is_some() {
            return None;
        }
        live.snapshot.with(|snapshot| {
            let lines = shown
                .dismissed_warnings
                .read()
                .remaining(&snapshot.as_ref()?.warnings);
            (!lines.is_empty()).then_some(lines)
        })
    });
    let ranges = Memo::new_owning(move |held: Option<Ranges>| {
        live.events.track();
        live.windows.track();
        let mut held = held.unwrap_or_default();
        let changes = live.snapshot.with_untracked(|snapshot| {
            let snapshot = snapshot.as_ref()?;
            let mut windows = live.windows.write_untracked();
            let window = windows.current_mut()?;
            let outlines = live.outlines.read();
            let caller = outlines
                .get(window.agent())
                .map(|agent| &agent.location.target);
            Some(window.project(snapshot, caller))
        });
        let Some(changes) = changes else {
            return (Ranges::default(), true);
        };
        let changed = held.apply(changes);
        (held, changed)
    });
    let items =
        Memo::new(move |_| ranges.with(|ranges| ranges.rows.values().cloned().collect::<Vec<_>>()));
    let tail = move |items: &Items| {
        if !items.streaming() {
            return Vec::new();
        }
        live.responses.track();
        live.snapshot.with(|snapshot| match snapshot {
            Some(snapshot) => items.tail(
                snapshot,
                shown.chat.get(),
                &mut live.windows.write_untracked(),
            ),
            None => Vec::new(),
        })
    };
    let standing = Memo::new(move |_| {
        let agent = shown.watched.get()?;
        live.snapshot.with(|snapshot| {
            let snapshot = snapshot.as_ref()?;
            let activity = snapshot.activity.get(&agent)?;
            let asks = !snapshot.views.prompts.is_empty();
            let text = standing::activity(&activity.state, asks)?;
            Some(Standing {
                glyph: Glyph::Working,
                text,
                since: Some(activity.since),
            })
        })
    });
    // The shared configuration, followed while a failure shown may be a lapsed login, which
    // says whether its provider keeps one now.
    let unauthenticated = Memo::new(move |_| ranges.with(|ranges| ranges.unauthenticated));
    let held = expect_context::<Held>();
    let configuration = live::follow(held.link, move || {
        unauthenticated
            .get()
            .then_some(Configuring(Named::Config, TheirSkills::Hidden))
    });
    let cards = Memo::new(move |_| {
        let card = shown.pending.card.read();
        let watched = shown.watched.read();
        match (card.as_ref(), watched.as_ref()) {
            (Some(card), Some(agent)) => Cards::of(card, agent),
            _ => Cards::default(),
        }
    });
    let opened = Opened {
        families: shown.active_jobs.families,
        cards,
        chosen: RwSignal::new(HashMap::new()),
        rows: RwSignal::new(Vec::new()),
        panel: Callback::new(|row| view! { <ToolDetails row=row/> }.into_any()),
        // A script's calls change only with the session's events: no streamed delta reads
        // them again.
        under: Callback::new(move |parent| {
            let drawn = StoredValue::new_local(Drawn::default());
            Memo::new(move |_| {
                live.events.track();
                let mut under = live.windows.with(|window| {
                    live.snapshot
                        .with_untracked(|snapshot| match (window.current(), snapshot) {
                            (Some(window), Some(snapshot)) => drawn
                                .try_update_value(|drawn| window.under(snapshot, parent, drawn))
                                .unwrap_or_default(),
                            _ => Vec::new(),
                        })
                });
                if shown.chat.get() {
                    let cards = cards.read();
                    under.retain(|line| !matches!(line, Under::Row(_, row) if cards.shows(row)));
                }
                under
            })
        }),
        pages: live.call_pages(),
        attachment: Callback::new(attachment),
        lapsed: Callback::new(move |failure: Failure| {
            Signal::derive(move || {
                configuration
                    .held
                    .with(|held| failure.lapsed(held.as_ref()?))
            })
        }),
    };
    let talk = Memo::new(move |_| shown.chat.get() || tab.get() == AgentTab::Conversation);
    let on = move |at: AgentTab| Signal::derive(move || !shown.chat.get() && tab.get() == at);
    // Hidden, the conversation has no size to follow its end in or to fill: it is placed
    // again as it is shown.
    let seen = Memo::new(move |_| talk.get() && shown.visible(Side::Left));
    let scroller = NodeRef::<html::Div>::new();
    let places = StoredValue::new(HashMap::<AgentId, Place>::new());
    let top = StoredValue::new(None::<i32>);
    let restoring = StoredValue::new(false);
    let last_top = StoredValue::new(0);
    // Distance from the end while prepending a page to the current window.
    let anchor = StoredValue::new(None::<i32>);
    Effect::new(move |before: Option<Option<AgentId>>| {
        let watched = shown.watched.get();
        places.update_value(|places| {
            if let Some(left) = before.flatten() {
                places.insert(
                    left,
                    Place {
                        chosen: std::mem::take(&mut *opened.chosen.write_untracked()),
                        rows: std::mem::take(&mut *opened.rows.write_untracked()),
                        top: top.get_value(),
                    },
                );
            }
            let place = watched
                .as_ref()
                .and_then(|agent| places.remove(agent))
                .unwrap_or_default();
            opened.chosen.set(place.chosen);
            opened.rows.set(place.rows);
            top.set_value(place.top);
        });
        anchor.set_value(None);
        restoring.set_value(true);
        watched
    });
    let scrolled = move |_| {
        let Some(scroller) = scroller.get_untracked() else {
            return;
        };
        if restoring.get_value() || !seen.get_untracked() {
            return;
        }
        let offset = scroller.scroll_top();
        let from_end = scroller.scroll_height() - offset;
        // Only scrolling up stops following, not content growing before the browser
        // reports a scroll we placed at the end.
        if from_end <= scroller.client_height() + NEAR {
            top.set_value(None);
        } else if offset < last_top.get_value() || top.get_value().is_some() {
            top.set_value(Some(offset));
        }
        if offset < last_top.get_value() && offset <= NEAR * 8 && live.earlier() {
            anchor.set_value(Some(from_end));
        }
        last_top.set_value(offset);
    };
    // After each change is drawn (a script's calls draw from the window, not the items),
    // and each page read before, which may draw nothing: back where the reader was against
    // the end, or at the end while they follow it.
    Effect::new(move |_| {
        live.events.track();
        live.responses.track();
        standing.track();
        warnings.track();
        live.windows.track();
        live.reading.track();
        shown.watched.track();
        if !seen.get() {
            return;
        }
        request_animation_frame(move || {
            let Some(Some(scroller)) = scroller.try_get_untracked() else {
                return;
            };
            if seen.try_get_untracked() != Some(true) {
                return;
            }
            if restoring.get_value() {
                restoring.set_value(false);
                scroller
                    .set_scroll_top(top.get_value().unwrap_or_else(|| scroller.scroll_height()));
            } else if let Some(from_end) = anchor.get_value() {
                if live.reading.try_get_untracked() == Some(false) {
                    anchor.set_value(None);
                    scroller.set_scroll_top(scroller.scroll_height() - from_end);
                    top.set_value(Some(scroller.scroll_top()));
                }
            } else if top.get_value().is_none() {
                scroller.set_scroll_top(scroller.scroll_height());
            }
            last_top.set_value(scroller.scroll_top());
            // A column that does not fill the pane cannot be scrolled to ask for the page
            // before: it is read while one is left.
            if scroller.scroll_height() <= scroller.client_height() + NEAR {
                live.earlier();
            }
        });
    });
    // Keep asking for the preceding page until the reply is held. Re-observing after
    // lag stops the read, not the reveal, so the new window picks up where it left off.
    Effect::new(move |_| {
        let Some((reply, request)) = live.revealing.get() else {
            return;
        };
        if live.reading.get() {
            return;
        }
        if !live
            .windows
            .with(|windows| windows.current().is_some_and(|window| window.holds(reply)))
        {
            live.earlier();
            return;
        }
        live.revealing.set(None);
        shown.show_conversation();
        let agent = shown.watched.get_untracked();
        request_animation_frame(move || {
            if shown.watched.try_get_untracked() != Some(agent)
                || seen.try_get_untracked() != Some(true)
            {
                return;
            }
            let Some(Some(scroller)) = scroller.try_get_untracked() else {
                return;
            };
            let selector = format!("[data-record=\"{request}\"], [data-record=\"{reply}\"]");
            if let Ok(Some(found)) = scroller.query_selector(&selector) {
                // The agent may have changed while the conversation was hidden. The
                // reveal takes the place of restoring that agent's previous position.
                restoring.set_value(false);
                anchor.set_value(None);
                found.scroll_into_view();
                let offset = scroller.scroll_top();
                top.set_value(Some(offset));
                last_top.set_value(offset);
            }
        });
    });
    view! {
        <section class="agent-pane">
            {move || child.get().map(|child| {
                let name = live.name(&child);
                view! {
                    <div class="agent-pane-child">
                        <span>"Showing "<span class="agent-pane-child-name">{name}</span></span>
                        <span class="agent-pane-gap"></span>
                        <Button label="Back to root" variant=Variant::Text size=Size::Row on_press=move |()| {
                            if let Some(root) = shown.root.get_untracked() {
                                live.watch(root);
                            }
                        }/>
                    </div>
                }
            })}
            {move || live.unwatched.get().map(|refused| view! {
                <div class="agent-pane-warnings"><Notice tone=NoticeTone::Bad lines=vec![refused]/></div>
            })}
            <Kept shown=talk class="agent-pane-view">
                {move || warnings.get().map(|lines| {
                    let count = crate::workbench::counted(lines.len() as u64, "warning", "warnings");
                    let title = format!("Opened with {count}");
                    let dismiss = move |()| {
                        if let Some(lines) = warnings.read_untracked().as_ref() {
                            shown.dismissed_warnings.update(|dismissed| dismissed.dismiss(lines));
                        }
                    };
                    let label = title.clone();
                    view! {
                        <div class="agent-pane-notices" class:agent-pane-narrow=narrow>
                            <div class="agent-pane-lines" tabindex="0" role="region" aria-label=label>
                                <Notice tone=NoticeTone::Warn title lines/>
                            </div>
                            <Button label="Dismiss warnings" icon=IconName::Close icon_only=true
                                variant=Variant::Ghost size=Size::Row on_press=dismiss/>
                        </div>
                    }
                })}
                <div class="agent-pane-scroll" tabindex="-1" node_ref=scroller on:scroll=scrolled>
                    <div class="agent-pane-column" class:agent-pane-narrow=narrow>
                        {move || live.reading.get().then(|| view! { <div class="agent-pane-reading"></div> })}
                        <Transcript items=items tail=tail chat=shown.chat opened=opened standing=standing/>
                        {move || (live.phase.get() == Phase::Open && live.windows.with(|w| w.current().is_some_and(|w| w.is_empty()))).then(|| view! {
                            <Notice boxed=false lines=vec!["No messages yet.".to_owned()]/>
                        })}
                    </div>
                </div>
            </Kept>
            <Kept shown=on(AgentTab::Requests) class="agent-pane-view"><RequestsView/></Kept>
            <Kept shown=on(AgentTab::Jobs) class="agent-pane-view"><JobsView/></Kept>
            <div class="agent-pane-foot">
                <div class="agent-pane-column" class:agent-pane-narrow=narrow>
                    <InlineAsks/>
                    <SessionEnd/>
                </div>
            </div>
        </section>
    }
}

/// The box a message to the root is written in, or, where the session takes none, why.
#[component]
fn SessionEnd() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    let failed = Memo::new(move |_| {
        live.snapshot
            .with(|snapshot| Some(snapshot.as_ref()?.phase.failure()?.to_string()))
    });
    // The router can briefly show the new address in the outgoing route. Only
    // the mounted, writable composer takes the selection. Yield to other controls
    // while it opens, and remember if rejoining removed a focused field.
    let navigation = expect_context::<Navigation>();
    let selected = Compose::Session(shown.detail);
    let typing = StoredValue::new(false);
    let focus = window_event_listener(leptos::ev::focusin, move |event| {
        if navigation.compose.get_untracked() == Some(selected) {
            navigation.compose.set(None);
        }
        let target = event_target::<web_sys::Element>(&event);
        typing.set_value(
            target
                .matches(".agent-pane-foot .composer-text")
                .unwrap_or(false),
        );
    });
    on_cleanup(move || focus.remove());
    // Drawn again only as what ends the pane changes, never as the session is observed again.
    let outdated = expect_context::<Held>().outdated;
    let end = Memo::new(move |_| match (live.phase.get(), live.read_only.get()) {
        // The server may have closed this session on shutdown, or this
        // visit may never join it. Neither should hide the local input.
        _ if outdated.get() && live.draft.unfinished() => End::Composer,
        (Phase::Open, _) if let Some(failure) = failed.get() => End::Stopped(failure),
        (Phase::Closed(closure), _) => End::Closed(closure),
        (Phase::Open, Some(why)) => End::ReadOnly(why),
        (Phase::Open, None) => End::Composer,
        _ => End::Opening,
    });
    move || match end.get() {
        End::Stopped(failure) => view! {
            <div class="session-closed">
                <Notice
                    tone=NoticeTone::Bad
                    title="Session stopped"
                    lines=vec![format!("Its journal could not be written: {failure}")]
                />
            </div>
        }
        .into_any(),
        End::Closed(closure) => view! {
            <div class="session-closed">
                <Notice
                    tone=NoticeTone::Bad
                    lines=vec![closure.to_string()]
                    actions=vec![crate::components::Action {
                        on_press: Some(Callback::new(move |()| reopen(shown))),
                        ..crate::components::Action::new("Open again", Variant::Neutral)
                    }]
                />
            </div>
        }
        .into_any(),
        End::ReadOnly(why) => view! {
            <div class="session-read-only">"Read only: "{why}</div>
        }
        .into_any(),
        End::Composer => {
            if typing.get_value() {
                navigation.compose.set(Some(selected));
            }
            view! { <SessionComposer/><ComposerScope/> }.into_any()
        }
        End::Opening => ().into_any(),
    }
}

/// The session's location or chat label, the root's usage and the watched agent's context.
#[component]
fn ComposerScope() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    let location = move || {
        if shown.chat.get() {
            return None;
        }
        let Shelter { name, path } = Shelter::of(&shown.site.get()?);
        Some(match path {
            Some(path) => format!("{name}:{path}"),
            None => name,
        })
    };
    let used = Memo::new(move |_| {
        if shown.chat.get() {
            return None;
        }
        let root = shown.root.get()?;
        live.snapshot.with(|snapshot| {
            let snapshot = snapshot.as_ref()?;
            Some(snapshot.usage.get(&root).copied().unwrap_or_default())
        })
    });
    let gauge = Memo::new(move |_| {
        let agent = shown.watched.get()?;
        let context = live
            .snapshot
            .with(|snapshot| snapshot.as_ref()?.views.context.get(&agent).cloned());
        Some((live.name(&agent), context))
    });
    view! {
        <div class="composer-scope">
            {move || shown.chat.get().then_some("Chat")}
            {move || location().map(|path| view! { <span class="composer-location" title=path>{path.clone()}</span> })}
            {move || used.get().map(|totals| view! { <span class="composer-usage">{usage(&totals)}</span> })}
            {move || gauge.get().map(|(name, context)| view! { <ContextRing name context caption=true/> })}
        </div>
    }
}

/// What the foot of the agent pane ends in.
#[derive(Clone, PartialEq)]
enum End {
    /// Its journal could not be written, for this reason.
    Stopped(String),
    Closed(skyhook_display::Closure),
    ReadOnly(String),
    Composer,
    Opening,
}

/// Join the session shown again, as it is now.
fn reopen(shown: Shown) {
    let held = expect_context::<Held>();
    let Some(sessions) = held.link.0.get_untracked() else {
        return;
    };
    shown.live.phase.set(Phase::Opening);
    shown.live.hold(sessions, shown.detail.id, None);
}
