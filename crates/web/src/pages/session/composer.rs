//! The message a person writes to a session's root, and what it runs on: what its root runs
//! on until another delegation, model or mode is chosen for the next message; the messages
//! queued for it, edited in place or removed.

use leptos::prelude::*;
use skyhook_display::agent::{RowId, Seen};
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::config::mode::ModeName;
use skyhook_display::{Activate, EditRow, Enqueue, Interrupt, Queued, Withdraw};

use crate::components::{
    Button, Composer, ComposerAttach, ComposerKind, ComposerMode, ComposerModel, MessageQueue,
    ModeChoices, Secondary, Size, Variant, narrow,
};
use crate::conversation::composer::{Sending, blank, interruptible, usage};
use crate::draft::{self, Editing, Next, unnamed};

use super::{Shown, Side};

/// Attachment reads stay with the message that requested them, even while
/// the other message is on screen.
#[derive(Clone, Copy)]
struct Fields {
    text: RwSignal<String>,
    attach: ComposerAttach,
    choice: RwSignal<Option<ModelChoice>>,
    mode: RwSignal<Option<ModeName>>,
}

impl Fields {
    fn new(refused: RwSignal<Option<String>>) -> Self {
        Self {
            text: RwSignal::new(String::new()),
            attach: ComposerAttach::new(refused),
            choice: RwSignal::new(None),
            mode: RwSignal::new(None),
        }
    }

    fn take(self) -> Queued {
        Queued {
            text: std::mem::take(&mut *self.text.write()),
            attachments: self.attach.take(),
            choice: self.choice.write().take(),
            mode: self.mode.write().take(),
        }
    }

    fn show(self, message: Queued) {
        self.text.set(message.text);
        self.attach.show(message.attachments);
        self.choice.set(message.choice);
        self.mode.set(message.mode);
    }
}

#[derive(Clone, Copy)]
pub struct Draft {
    writing: Fields,
    editing: Fields,
    edit: RwSignal<Editing>,
    unsent: RwSignal<draft::Unsent>,
    pub refused: RwSignal<Option<String>>,
    pub picking: RwSignal<bool>,
    pub moding: RwSignal<bool>,
    mounted: RwSignal<bool>,
    sending: RwSignal<bool>,
    tasks: crate::page::Tasks,
    claims: crate::page::Tasks,
    named: StoredValue<draft::Names>,
}

impl Draft {
    pub fn new() -> Self {
        let refused = RwSignal::new(None);
        let draft = Self {
            writing: Fields::new(refused),
            editing: Fields::new(refused),
            edit: RwSignal::new(Editing::Idle),
            unsent: RwSignal::new(draft::Unsent::default()),
            refused,
            picking: RwSignal::new(false),
            moding: RwSignal::new(false),
            mounted: RwSignal::new(false),
            sending: RwSignal::new(false),
            tasks: crate::page::Tasks::here(),
            claims: crate::page::Tasks::here(),
            named: StoredValue::new(draft::Names::default()),
        };
        // This runs under the draft, not the visit that held the row. Do
        // not take (and cancel) the reads or reuse these fields until ready.
        Effect::new(move |_| {
            if draft
                .edit
                .with(|edit| matches!(edit, Editing::Recovering(_)))
                && draft.editing.attach.ready(|_| ()).is_some()
            {
                let message = draft.editing.take();
                draft
                    .edit
                    .write()
                    .recover(message, &mut draft.unsent.write());
            }
        });
        draft
    }

    pub fn unfinished(self) -> bool {
        self.sending.get()
            || self
                .edit
                .with(|edit| !matches!(edit, Editing::Idle | Editing::Claiming))
            || self.unsent.with(|rows| !rows.messages().is_empty())
            || self.writing.text.with(|text| !text.is_empty())
            || self.writing.attach.unfinished()
            || self.writing.choice.with(Option::is_some)
            || self.writing.mode.with(Option::is_some)
    }

    fn active(self) -> bool {
        self.edit.with(|edit| matches!(edit, Editing::Active(_)))
    }

    fn fields(self) -> Fields {
        if self.active() {
            self.editing
        } else {
            self.writing
        }
    }

    /// Only an unfinished edit returns to local input here. A submitted
    /// finish still has its own viewer and will answer the draft itself.
    pub fn leave(self) {
        self.claims.end();
        self.edit.write().leave();
        self.picking.set(false);
        self.moding.set(false);
        self.refused.set(None);
    }

    fn start(self, row: RowId, original: Queued) {
        let mut message = original.clone();
        self.named
            .with_value(|names| names.restore(row, &mut message.attachments));
        self.editing.show(message);
        self.edit
            .set(Editing::Active(draft::Edit { row, original }));
    }

    fn finish(self, shown: Shown, save: bool) {
        if !untrack(|| self.active()) {
            return;
        }
        let message = self.editing.take();
        let request = self.edit.write().finish(save.then_some(message));
        shown
            .live
            .call_in(self.tasks, request, self.refused, move |result| {
                let retry = self.edit.write().complete(
                    result.is_some(),
                    &mut self.named.write_value(),
                    &mut self.unsent.write(),
                );
                if let Some(message) = retry {
                    self.editing.show(message);
                }
            });
    }
}

/// Resolve only the fields belonging to the message in question.
fn next(shown: Shown, fields: Fields) -> Option<Next> {
    let live = shown.live;
    let facts = live.facts.read();
    let facts = facts.as_ref()?;
    live.outlines.with(|outlines| {
        let root = outlines.get(&facts.root)?;
        Some(Next::of(
            root,
            &facts.catalog,
            fields.choice.get(),
            fields.mode.get(),
        ))
    })
}

pub(super) fn next_mode(shown: Shown, draft: Draft) -> Option<ModeName> {
    next(shown, draft.fields())?.mode
}

/// A retry belongs above the box when it is visible. The menu also offers Continue
/// when reopening alone can resume work the observation does not show.
#[component]
pub(super) fn ContinueButton(
    refused: RwSignal<Option<String>>,
    #[prop(optional, into)] close_menu: Option<Callback<()>>,
) -> impl IntoView {
    let shown = expect_context::<Shown>();
    let draft = shown.live.draft;
    // An unfinished edit can stay open while the root resumes without that row.
    let request = move || next(shown, draft.writing)?.continuing();
    let offered = Memo::new(move |_| {
        shown.live.snapshot.with(|snapshot| {
            snapshot.as_ref().is_some_and(|snapshot| {
                let by_box =
                    || draft.mounted.get() && shown.visible(Side::Left) && snapshot.continuable();
                match close_menu {
                    None => by_box(),
                    Some(_) => snapshot.offers_continue() && !by_box(),
                }
            })
        }) && request().is_some()
    });
    let variant = if close_menu.is_some() {
        Variant::Text
    } else {
        Variant::Primary
    };
    let resume = move |()| {
        if let Some(close) = close_menu {
            close.run(());
        }
        if let Some(request) = untrack(request) {
            shown.live.call(request, refused, |_| {});
        }
    };
    move || {
        offered.get().then(|| {
            view! {
                <Button label="Continue" variant=variant size=Size::Toolbar on_press=resume/>
            }
        })
    }
}

/// What the next message runs on and in, as the box chooses them wide and a phone's header
/// does narrow: the delegations and models offered, and the modes.
pub fn choosers(shown: Shown) -> (ComposerModel, Signal<Option<ComposerMode>>) {
    let live = shown.live;
    let draft = live.draft;
    let catalog = move || {
        live.facts
            .with(|facts| Some(facts.as_ref()?.catalog.clone()))
    };
    let choices =
        Signal::derive(move || catalog().as_deref().map(draft::choices).unwrap_or_default());
    let selected = Memo::new(move |_| next(shown, draft.fields()));
    let gone = Signal::derive(move || {
        selected.with(|next| next.as_ref()?.gone.as_ref().map(ToString::to_string))
    });
    let value = Signal::derive(move || selected.with(|next| next.as_ref()?.choice.clone()));
    let changed = Signal::derive(move || {
        selected.with(|next| next.as_ref().is_some_and(|next| next.changed))
    });
    let model = ComposerModel {
        choices,
        value,
        on_pick: Callback::new(move |next: ModelChoice| {
            let retrying = || {
                shown.root.get_untracked().is_some_and(|root| {
                    live.snapshot.with_untracked(|snapshot| {
                        snapshot
                            .as_ref()
                            .is_some_and(|snapshot| snapshot.requests.retrying(&root))
                    })
                })
            };
            if draft
                .edit
                .with_untracked(|edit| matches!(edit, Editing::Idle | Editing::Claiming))
                && (gone.get_untracked().is_some() || retrying())
            {
                live.call(
                    Activate {
                        choice: next.clone(),
                    },
                    draft.refused,
                    |_| {},
                );
            }
            untrack(|| draft.fields()).choice.set(Some(next));
        }),
        open: draft.picking.into(),
        on_open: Callback::new(move |open| draft.picking.set(open)),
        changed,
        gone,
    };
    let modes = Signal::derive(move || catalog().as_deref().map(draft::modes).unwrap_or_default());
    let mode = ComposerMode {
        choices: ModeChoices {
            modes,
            value: Signal::derive(move || {
                selected.with(|next| match next {
                    Some(next) if !next.mode_ready => "Choose mode".to_owned(),
                    Some(next) => next
                        .mode
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                    None => String::new(),
                })
            }),
            on_pick: Callback::new(move |name: String| {
                if let Ok(name) = name.parse() {
                    untrack(|| draft.fields()).mode.set(Some(name));
                }
            }),
        },
        open: draft.moding.into(),
        on_open: Callback::new(move |open| draft.moding.set(open)),
    };
    let pick = Memo::new(move |_| {
        selected.with(|next| {
            next.as_ref()
                .is_some_and(|next| next.pick_mode(shown.chat.get()))
        })
    });
    let mode = Signal::derive(move || pick.get().then_some(mode));
    (model, mode)
}

#[component]
pub fn SessionComposer() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    let draft = live.draft;
    draft.mounted.set(true);
    on_cleanup(move || {
        draft.mounted.try_set(false);
    });
    let activity = Memo::new(move |_| {
        let root = shown.root.get()?;
        live.snapshot
            .with(|snapshot| snapshot.as_ref()?.activity.get(&root).cloned())
    });
    let sending =
        Memo::new(move |_| activity.with(|root| Sending::of(root.as_ref(), draft.active())));
    let chat = shown.chat;
    let placeholder = Signal::derive(move || {
        let idle = if chat.get() {
            "Ask a follow-up"
        } else {
            "Message"
        };
        sending.get().placeholder(idle).to_owned()
    });
    let (model, mode) = choosers(shown);
    let sendable = Signal::derive(move || {
        let fields = draft.fields();
        live.joins.with(Option::is_some)
            && !draft.sending.get()
            && !draft.edit.with(Editing::pending)
            && !model.holds_back()
            && next(shown, fields).is_some_and(|next| next.mode_ready)
            && fields
                .attach
                .ready(|files| fields.text.with(|text| !blank(text, files)))
                .unwrap_or(false)
    });
    let send = Callback::new(move |()| {
        if !sendable.get_untracked() {
            return;
        }
        if untrack(|| draft.active()) {
            return draft.finish(shown, true);
        }
        let message = draft.writing.take();
        draft.sending.set(true);
        let seen = Seen::At(
            live.snapshot
                .with_untracked(|s| s.as_ref().map_or(0, |s| s.revision)),
        );
        let enqueue = Enqueue {
            prompts: vec![Queued {
                attachments: message.attachments.iter().cloned().map(unnamed).collect(),
                text: message.text.clone(),
                choice: message.choice.clone(),
                mode: message.mode.clone(),
            }],
            seen,
        };
        live.call_in(draft.tasks, enqueue, draft.refused, move |reply| {
            draft.sending.set(false);
            if let Some(row) = reply.and_then(|reply| reply.rows.first().copied()) {
                draft
                    .named
                    .update_value(|names| names.remember(row, &message.attachments));
            } else {
                draft.unsent.update(|rows| rows.keep(message));
            }
        });
    });
    let interrupt = Callback::new(move |()| live.call(Interrupt, draft.refused, |_| {}));
    let secondary = Signal::derive(move || {
        activity.with(|root| interruptible(root.as_ref()).then(|| "Interrupt".to_owned()))
    });
    let used = Signal::derive(move || {
        let root = shown.root.get()?;
        live.snapshot.with(|snapshot| {
            let snapshot = snapshot.as_ref()?;
            let totals = snapshot.usage.get(&root).copied().unwrap_or_default();
            Some(usage(&totals, snapshot.views.context.get(&root)))
        })
    });
    let can_edit = Signal::derive(move || draft.edit.with(|edit| matches!(edit, Editing::Idle)));
    let edit = Callback::new(move |row: RowId| {
        if !can_edit.get_untracked() {
            return;
        }
        draft.edit.set(Editing::Claiming);
        live.call_in(
            draft.claims,
            EditRow { row },
            draft.refused,
            move |message| {
                if let Some(message) = message {
                    draft.start(row, message);
                } else {
                    draft.edit.set(Editing::Idle);
                }
            },
        );
    });
    let remove =
        Callback::new(move |row: RowId| live.call(Withdraw { row }, draft.refused, |_| {}));
    let restoring_disabled =
        Signal::derive(move || !can_edit.get() || draft.writing.attach.ready(|_| ()).is_none());
    let unsent_row = move |(at, message): (usize, &Queued)| {
        let preview = message.text.lines().next().unwrap_or_default().to_owned();
        let restore = move |()| {
            let message = draft.unsent.try_update(|rows| {
                let message = rows.take(at);
                rows.keep(draft.writing.take());
                message
            });
            if let Some(message) = message {
                draft.writing.show(message);
            }
        };
        view! {
            <li class="message-queue-row">
                <span class="message-queue-state">"Not sent"</span>
                <span class="message-queue-attachments">{preview}</span>
                <Button label="Restore" variant=Variant::Neutral size=Size::Row disabled=restoring_disabled on_press=restore/>
                <Button label="Remove" variant=Variant::Neutral size=Size::Row on_press=move |()| draft.unsent.update(|rows| drop(rows.take(at)))/>
            </li>
        }
    };
    let unsent = move || {
        draft.unsent.with(|rows| {
            rows.messages()
                .iter()
                .enumerate()
                .map(unsent_row)
                .collect_view()
        })
    };
    let child = move || !chat.get() && shown.watched.get() != shown.root.get();
    // A phone's header chooses what the next message runs on and in, not its box.
    let narrow = narrow();
    let composer = move || {
        let fields = draft.fields();
        let (wide, as_chat) = (!narrow.get(), chat.get());
        view! {
        <Composer
            kind=if as_chat { ComposerKind::Chat } else { ComposerKind::Session }
            placeholder=placeholder
            text=fields.text
            on_text=move |text| fields.text.set(text)
            sendable=sendable
            on_send=send
            primary=Signal::derive(move || Some(sending.get().primary().to_owned()))
            quiet=Signal::derive(move || sending.get().quiet())
            secondary=Secondary {
                label: secondary,
                on_press: interrupt,
            }
            model=wide.then_some(model)
            mode=if wide { mode.get() } else { None }
            attach=fields.attach
            usage=Signal::derive(move || used.get().filter(|_| !chat.get()))
            refused=draft.refused
        />
        }
    };
    view! {
        <MessageQueue activity=activity can_edit=can_edit on_edit=edit on_remove=remove/>
        <ol class="message-queue">{unsent}</ol>
        <div class="session-composer-context">
            {move || child().then(|| view! { <strong>"To root"</strong> })}
            {move || draft.active().then(|| view! {
                <strong>"Editing queued message"</strong>
                <Button label="Cancel edit" size=Size::Toolbar variant=Variant::Neutral on_press=move |()| draft.finish(shown, false)/>
            })}
            <ContinueButton refused=draft.refused/>
        </div>
        {composer}
    }
}
