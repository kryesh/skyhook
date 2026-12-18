//! The directory of a machine a new session works in: typed, completed from the
//! directories the machine lists under what is typed, or one used there before, the older
//! of those asked for a page at a time, or why those could not be read. Its holder owns the
//! path, what completes it and the directories used before.

use leptos::prelude::*;

use super::{
    Completes, Field, FieldNote, ListPanel, ListRow, LoadMore, MoreKind, MoreVariant, Older,
    RowControl, SectionLabel, Segment, Segmented, Size,
};
use crate::completion::{Asked, Move};

/// The id of the list the path is completed from.
const LIST: &str = "workspace-directories";

/// The id of the words naming the path, which name the list too.
const LABEL: &str = "workspace-label";

#[component]
pub fn WorkspacePicker(
    /// The machine's name.
    #[prop(into)]
    machine: Signal<String>,
    #[prop(into)] path: Signal<String>,
    #[prop(into)] on_path: Callback<String>,
    /// The directories used there before, the newest first.
    #[prop(into)]
    used: Signal<Vec<String>>,
    /// How many of them there are, and what asks for the older ones, while there are more.
    #[prop(into)]
    more: Signal<Option<Older>>,
    /// Why they could not be read, while they could not.
    #[prop(into)]
    unlisted: Signal<Option<String>>,
    /// The names of the directories that complete what is typed, in name order.
    #[prop(into)]
    completions: Signal<Vec<String>>,
    /// Told whether the path has the focus, while which it is completed.
    #[prop(into)]
    on_focus: Callback<bool>,
) -> impl IntoView {
    let label = Signal::derive(move || format!("Workspace on {}", machine.get()));
    let options = Signal::derive(move || {
        used.with(|used| {
            used.iter()
                .map(|path| Segment::new(path.clone(), path.clone()))
                .collect::<Vec<_>>()
        })
    });

    // What is highlighted is of the names shown, so nothing is once they change; Escape
    // closes the list until the path changes.
    let highlighted = RwSignal::new(None::<usize>);
    let closed = RwSignal::new(false);
    let focused = RwSignal::new(false);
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
        on_focus: Callback::new(move |now: bool| {
            focused.try_set(now);
            on_focus.try_run(now);
        }),
    };
    let rows =
        move || completions.with(|names| names.iter().cloned().enumerate().collect::<Vec<_>>());
    view! {
        <div class="workspace-picker">
            <SectionLabel text=label level=None id=LABEL/>
            <div class="workspace-picker-path">
                <Field id="workspace" value=path mono=true on_change=on_path completes/>
                {move || open.get().then(|| view! {
                    <ListPanel fill=true id=LIST role="listbox" labelled_by=LABEL>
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
                    </ListPanel>
                })}
            </div>
            {move || used.with(|used| !used.is_empty()).then(|| view! {
                <div class="workspace-picker-used">
                    <Segmented pills=true size=Size::Row mono=true options=options value=path on_change=on_path/>
                    {move || more.get().map(|more| view! {
                        <LoadMore shown=more.shown total=more.total kind=MoreKind::Older(more.noun) variant=MoreVariant::Link on_more=more.on_more/>
                    })}
                </div>
            })}
            {move || unlisted.get().map(|text| view! { <FieldNote text error=true/> })}
        </div>
    }
}
