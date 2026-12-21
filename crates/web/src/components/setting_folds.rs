//! Rare settings, folded under the name that says what they are; a fold names how many of
//! them are set.

use crate::settings::Fold;
use leptos::prelude::*;

use super::{Disclosure, DisclosureStyle, Notes, OnEdit, Placed, SettingRows, Span, Tone};

#[component]
pub fn SettingFolds(
    #[prop(optional, into)] key: String,
    #[prop(into)] folds: Signal<Vec<Fold>>,
    #[prop(optional, into)] notes: Signal<Notes>,
    #[prop(optional)] read_only: bool,
    #[prop(optional)] placed: Placed,
    #[prop(into)] on_edit: OnEdit,
) -> impl IntoView {
    let open = RwSignal::new(Vec::<String>::new());
    let placed = StoredValue::new(placed);
    let labels = Memo::new(move |_| {
        folds.with(|folds| {
            folds
                .iter()
                .map(|fold| fold.label.clone())
                .collect::<Vec<_>>()
        })
    });
    view! {
        <For each=move || labels.get() key=String::clone let:label>
            {
                let fold = {
                    let label = label.clone();
                    Signal::derive(move || folds.with(|folds| folds.iter().find(|fold| fold.label == label).cloned()))
                };
                let rows = Signal::derive(move || fold.with(|fold| fold.as_ref().map(|fold| fold.rows.clone()).unwrap_or_default()));
                let key = format!("{key} {label}");
                let id = format!("fold-{}", super::slug(&key));
                let is_open = {
                    let label = label.clone();
                    Signal::derive(move || open.with(|open| open.contains(&label)))
                };
                let summary = vec![Span::new(label.clone()).strong()];
                let meta = Signal::derive(move || match fold.with(|fold| fold.as_ref().map_or(0, Fold::set)) {
                    0 => Vec::new(),
                    n => vec![Span::new(format!("{n} set")).tone(Tone::Muted)],
                });
                let toggled = label.clone();
                view! {
                    <div class="setting-folds">
                        <div class="setting-folds-head">
                            <Disclosure
                                summary=summary
                                meta=meta
                                open=is_open
                                controls=id.clone()
                                style=DisclosureStyle::Toolbar
                                on_toggle=move |next: bool| open.update(|open| match next {
                                    true => open.push(toggled.clone()),
                                    false => open.retain(|held| *held != toggled),
                                })
                            />
                        </div>
                        {move || is_open.get().then(|| view! {
                            <div id=id.clone() class="setting-folds-body">
                                <SettingRows key=key.clone() rows=rows notes=notes read_only=read_only placed=placed.get_value() on_edit=on_edit/>
                            </div>
                        })}
                    </div>
                }
            }
        </For>
    }
}
