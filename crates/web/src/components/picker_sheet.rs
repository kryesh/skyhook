//! What a session, or one about to start, runs on and in, picked in a sheet on a phone: its
//! mode, where it has one to pick, the delegation or model, said where the one it ran on is
//! no longer configured, and its approvals, where they are a choice.

use leptos::prelude::*;
use skyhook_display::config::delegation::ModelChoice as Chosen;
use skyhook_display::interaction::ApprovalMode;

use crate::draft::Choice;

use super::{
    ApprovalsChoice, Button, ModeChoices, ModeRows, ModelChoice, ModelGone, SectionLabel, Sheet,
    Size, Variant,
};

/// Whether a session's approvals are asked or allowed, and what picking one does.
#[derive(Clone, Copy)]
pub struct Approvals {
    pub value: Signal<Option<ApprovalMode>>,
    pub on_pick: Callback<ApprovalMode>,
}

#[component]
pub fn PickerSheet(
    #[prop(optional_no_strip)] modes: Option<ModeChoices>,
    #[prop(into)] choices: Signal<Vec<Choice>>,
    #[prop(into)] value: Signal<Option<Chosen>>,
    #[prop(into)] on_pick: Callback<Chosen>,
    /// The model the root ran on, which the configuration no longer has.
    #[prop(optional, into)]
    gone: Signal<Option<String>>,
    #[prop(optional_no_strip)] approvals: Option<Approvals>,
    #[prop(into)] now: Signal<i64>,
    #[prop(into)] on_close: Callback<()>,
) -> impl IntoView {
    let title = if modes.is_some() {
        "Mode and model"
    } else {
        "Model"
    };
    view! {
        <Sheet labelled="picker-sheet-title" now=now on_close=Some(on_close)>
            <div class="sheet-list-head">
                <h2 id="picker-sheet-title" class="sheet-list-title">{title}</h2>
                <Button label="Done" variant=Variant::Text size=Size::Touch on_press=on_close/>
            </div>
            {modes.map(|choices| view! {
                <div role="radiogroup" aria-labelledby="picker-sheet-mode" class="sheet-list-section">
                    <span class="sheet-list-label"><SectionLabel text="Mode" level=Some(3) id="picker-sheet-mode"/></span>
                    <ModeRows choices=choices/>
                </div>
            })}
            <div class="sheet-list-section">
                <span class="sheet-list-label"><SectionLabel text="Model" level=Some(3)/></span>
                {move || gone.get().map(|gone| view! { <span class="picker-sheet-gone"><ModelGone name=gone/></span> })}
                <ModelChoice choices=choices value=value on_pick=on_pick/>
            </div>
            {approvals.map(|Approvals { value, on_pick }| move || value.get().map(|held| view! {
                <div class="sheet-list-section picker-sheet-approvals">
                    <span class="sheet-list-label"><SectionLabel text="Approvals" level=Some(3)/></span>
                    <ApprovalsChoice value=held on_pick=on_pick/>
                </div>
            }))}
        </Sheet>
    }
}
