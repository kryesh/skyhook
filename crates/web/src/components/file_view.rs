//! One tab's editor bindings. The view follows its own key through changes of
//! selection; the explorer supplies access, reads and the destination of a save.

use std::sync::Arc;

use leptos::prelude::*;
use skyhook_display::words::Precision;

use super::{Button, Notice, NoticeTone, Size, StaleNotice, Variant};
use crate::opens::{Controls, Opens, Read, Reading, Refused, Sent};

/// The editor remains mounted through saves, external reads and paging.
#[derive(Clone, Debug, PartialEq)]
pub enum Drawn {
    Loading,
    Editor,
    Bytes(u64),
    Failed(String),
}

#[derive(Clone, Copy)]
pub struct FileView {
    pub drawn: Memo<Drawn>,
    pub partial: Memo<bool>,
    pub text: Memo<Arc<String>>,
    pub typed: Callback<Arc<String>>,
    pub controls: FileControls,
}

impl FileView {
    pub fn new<K, V>(
        key: StoredValue<K>,
        opens: RwSignal<Opens<K, V>, LocalStorage>,
        available: Memo<bool>,
        saved_at: Signal<Option<i64>>,
        read: impl Fn(K, Reading) + Copy + Send + Sync + 'static,
        send: impl Fn(Sent<K, V>) + Send + Sync + 'static,
    ) -> Self
    where
        K: Clone + PartialEq + Send + Sync + 'static,
        V: Clone + PartialEq + 'static,
    {
        let drawn = Memo::new(move |_| {
            key.with_value(|key| {
                opens.with(|opens| match opens.get(key).map(|open| &open.read) {
                    Some(Read::Text(..) | Read::Partial { .. }) => Drawn::Editor,
                    Some(Read::Bytes(bytes, _)) => Drawn::Bytes(*bytes),
                    Some(Read::Failed(said)) => Drawn::Failed(said.clone()),
                    Some(Read::Loading) | None => Drawn::Loading,
                })
            })
        });
        let partial = Memo::new(move |_| {
            key.with_value(|key| {
                opens.with(|opens| {
                    matches!(
                        opens.get(key).map(|open| &open.read),
                        Some(Read::Partial { .. })
                    )
                })
            })
        });
        // Typing in another file costs only a comparison, not a copy or an editor update.
        let text = Memo::new_owning(move |held: Option<Arc<String>>| {
            key.with_value(|key| {
                opens.with(|opens| {
                    let open = opens.get(key);
                    if let Some(draft) = open.and_then(|open| open.draft.as_ref()) {
                        let changed = held.as_ref() != Some(draft);
                        return (draft.clone(), changed);
                    }
                    let now = open.map(|open| open.text()).unwrap_or_default();
                    match held {
                        Some(held) if **held == *now => (held, false),
                        _ => (Arc::new(now.into_owned()), true),
                    }
                })
            })
        });
        let typed = Callback::new(move |text| {
            key.with_value(|key| {
                if let Some(Some(reading)) = opens.try_update(|opens| opens.typed(key, text)) {
                    read(key.clone(), reading);
                }
            });
        });
        let state = Memo::new(move |_| {
            key.with_value(|key| opens.with(|opens| Some(opens.get(key)?.controls())))
        });
        let offered = Memo::new(move |_| available.get() && !partial.get());
        let save = Callback::new(move |overwrite| {
            key.with_value(|key| {
                if offered.get_untracked()
                    && let Some(Some(sent)) = opens.try_update(|opens| opens.save(key, overwrite))
                {
                    send(sent);
                }
            });
        });
        let revert = Callback::new(move |()| {
            key.with_value(|key| {
                if offered.get_untracked()
                    && let Some(Some(reading)) = opens.try_update(|opens| opens.revert(key))
                {
                    read(key.clone(), reading);
                }
            });
        });
        Self {
            drawn,
            partial,
            text,
            typed,
            controls: FileControls {
                state,
                offered,
                saved_at,
                save,
                revert,
            },
        }
    }
}

#[derive(Clone, Copy)]
pub struct FileControls {
    state: Memo<Option<Controls>>,
    offered: Memo<bool>,
    saved_at: Signal<Option<i64>>,
    save: Callback<bool>,
    revert: Callback<()>,
}

impl FileControls {
    pub fn shortcut(self, event: web_sys::KeyboardEvent) {
        if (event.ctrl_key() || event.meta_key())
            && event.key() == "s"
            && self.offered.get_untracked()
        {
            event.prevent_default();
            self.save.run(false);
        }
    }

    pub fn notice(self) -> impl IntoView {
        move || {
            let state = self.state.get()?;
            let offered = state.overwrite() && self.offered.get();
            Some(match state.refused? {
                Refused::Changed => view! {
                    <StaleNotice said=Refused::Changed.said() offered=offered
                        on_overwrite=move |()| self.save.run(true) on_reload=self.revert/>
                }
                .into_any(),
                Refused::Said(said) => {
                    view! { <Notice tone=NoticeTone::Bad lines=vec![said]/> }.into_any()
                }
            })
        }
    }

    pub fn foot(self) -> impl IntoView {
        move || {
            let state = self.state.get()?;
            let status = if state.saving {
                "Saving…".to_owned()
            } else if state.dirty {
                "Unsaved".to_owned()
            } else if let Some(at) = self.saved_at.get() {
                format!(
                    "Saved at {}",
                    crate::page::local_time(at, Precision::Minutes)
                )
            } else {
                String::new()
            };
            Some(view! {
                <span role="status">{status}</span>
                {self.offered.get().then(|| view! {
                    <Button label="Revert" variant=Variant::Ghost size=Size::Row disabled=Signal::stored(!state.revert) on_press=self.revert/>
                    <Button label="Save" variant=if state.dirty { Variant::Primary } else { Variant::Neutral } size=Size::Row
                        disabled=Signal::stored(!state.save()) on_press=move |()| self.save.run(false)/>
                })}
            })
        }
    }
}
