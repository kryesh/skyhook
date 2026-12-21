//! Completing the directory path while creating a workspace.

use futures_util::future::AbortHandle;
use leptos::prelude::*;
use skyhook_display::{Directories, MachineId, identity::HostName};

use super::{Completes, Field, ListRow, RowControl};
use crate::{
    completion::{Ask, Asked, Listed, Move},
    live::Link,
    page,
};

/// How long typing pauses before the path is completed again from the directory it
/// completed from last.
const PAUSE_MS: i32 = 200;

/// The id of the list the path is completed from.
const LIST: &str = "workspace-directories";

/// The id of the words naming the path, which name the list too.
const LABEL: &str = "workspace-label";

/// A directory path, completed by the selected product on a machine accepting starts.
#[component]
pub fn WorkspacePath(
    link: Link,
    #[prop(into)] machine: Signal<Option<MachineId>>,
    #[prop(into)] product: Signal<Option<HostName>>,
    #[prop(into)] path: Signal<String>,
    #[prop(into)] on_path: Callback<String>,
    #[prop(into, default = Signal::stored("Directory".to_owned()))] label: Signal<String>,
    #[prop(optional, into)] disabled: Signal<bool>,
) -> impl IntoView {
    let tasks = page::Tasks::here();
    let focused = RwSignal::new(false);
    let now = Memo::new(move |_| {
        focused
            .get()
            .then(|| path.with(|path| Asked::of(path)))
            .flatten()
    });
    let answer = RwSignal::new(None::<Listed>);
    let awaited = StoredValue::new(None::<(Asked, AbortHandle)>);
    let pausing = StoredValue::new(None::<AbortHandle>);
    let unpause = move || {
        if let Some(held) = pausing.try_update_value(Option::take).flatten() {
            held.abort();
        }
    };
    let unawait = move || {
        if let Some((_, held)) = awaited.try_update_value(Option::take).flatten() {
            held.abort();
        }
    };
    let ask = move |asked: Asked| {
        unawait();
        let (Some(sessions), Some(machine), Some(product)) = (
            link.0.get_untracked(),
            machine.get_untracked(),
            product.get_untracked(),
        ) else {
            return;
        };
        let call = Directories {
            product,
            machine,
            dir: asked.dir.clone(),
            beginning: asked.beginning.clone(),
        };
        let asking = asked.clone();
        let task = tasks.spawn(async move {
            let replied = sessions.call(call).await;
            awaited.set_value(None);
            if let Ok(names) = replied {
                let arrived = now.with_untracked(|now| Listed::arrived(asked, names, now.as_ref()));
                if arrived.is_some() {
                    answer.try_set(arrived);
                }
            }
        });
        awaited.set_value(Some((asking, task)));
    };
    Effect::new(move |_| {
        machine.track();
        product.track();
        link.0.track();
        answer.set(None);
        unawait();
    });
    Effect::new(move |_| {
        let now = now.get();
        let held = answer.get();
        let awaiting =
            awaited.with_value(|awaited| awaited.as_ref().map(|(asked, _)| asked.clone()));
        unpause();
        match Ask::as_typed(now.as_ref(), held.as_ref(), awaiting.as_ref()) {
            Ask::Not if now.is_none() => unawait(),
            Ask::Not => {}
            Ask::Now(asked) => ask(asked),
            Ask::Paused(asked) => {
                unawait();
                let task = tasks.spawn(async move {
                    page::wait(PAUSE_MS).await;
                    pausing.set_value(None);
                    ask(asked);
                });
                pausing.set_value(Some(task));
            }
        }
    });
    let completions = Memo::new(move |_| {
        now.with(|now| {
            answer.with(|held| match (now, held) {
                (Some(now), Some(held)) => held.shown(now),
                _ => Vec::new(),
            })
        })
    });

    // What is highlighted is of the names shown, so nothing is once they change; Escape
    // closes the list until the path changes.
    let highlighted = RwSignal::new(None::<usize>);
    let closed = RwSignal::new(false);
    Effect::new(move |_| {
        completions.track();
        highlighted.set(None);
    });
    Effect::new(move |_| {
        path.track();
        closed.set(false);
    });
    let open = Memo::new(move |_| {
        focused.get() && !closed.get() && completions.with(|names| !names.is_empty())
    });
    let take = move |at: usize| {
        let name = completions.with_untracked(|names| names.get(at).cloned());
        let asked = path.with_untracked(|path| Asked::of(path));
        if let (Some(name), Some(asked)) = (name, asked) {
            on_path.run(asked.completed(&name));
        }
    };
    let on_key = Callback::new(move |key: String| {
        let shown = completions.with_untracked(Vec::len);
        let moved = match key.as_str() {
            "ArrowDown" => Move::Down,
            "ArrowUp" => Move::Up,
            "Enter" | "Tab" => {
                let at = highlighted.get_untracked().filter(|_| open.get_untracked());
                return at.map(take).is_some();
            }
            "Escape" if open.get_untracked() => {
                closed.set(true);
                return true;
            }
            _ => return false,
        };
        if shown == 0 {
            return false;
        }
        closed.set(false);
        highlighted.update(|at| *at = moved.from(*at, shown));
        true
    });
    let completes = Completes {
        list: LIST.to_owned(),
        open: open.into(),
        active: Signal::derive(move || {
            let at = highlighted.get().filter(|_| open.get())?;
            Some(format!("{LIST}-{at}"))
        }),
        on_key,
        on_focus: Callback::new(move |now| focused.set(now)),
    };
    let rows =
        move || completions.with(|names| names.iter().cloned().enumerate().collect::<Vec<_>>());
    view! {
        <div class="workspace-picker-path">
            <Field
                id="workspace" label=label value=path placeholder="Directory path" mono=true
                disabled=disabled autocomplete="off" on_change=on_path completes
            />
            {move || open.get().then(|| view! {
                <div class="workspace-picker-panel" id=LIST role="listbox" aria-labelledby=LABEL>
                    <For each=rows key=Clone::clone let:((at, name))>
                        <ListRow
                            title=name
                            mono=true
                            control=RowControl::Option {
                                id: format!("{LIST}-{at}"),
                                highlighted: Signal::derive(move || highlighted.get() == Some(at)),
                                on_press: Callback::new(move |()| take(at)),
                            }
                        />
                    </For>
                </div>
            })}
        </div>
    }
}
