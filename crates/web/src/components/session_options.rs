//! A new session's options: what it runs on, the mode it starts in, and, where they are a
//! choice, its approvals. Its holder owns each.

use crate::draft::Choice;
use leptos::prelude::*;
use skyhook_display::config::delegation::ModelChoice as Chosen;
use skyhook_display::interaction::ApprovalMode;

use super::{ApprovalsChoice, Control, Field, ModelPicker, Opt, SectionLabel, Size};

#[component]
pub fn SessionOptions(
    #[prop(into)] choices: Signal<Vec<Choice>>,
    #[prop(into)] choice: Signal<Option<Chosen>>,
    #[prop(into)] on_choose: Callback<Chosen>,
    /// Whether the list of choices is open.
    #[prop(into)]
    picking: Signal<bool>,
    #[prop(into)] on_picking: Callback<bool>,
    #[prop(into)] modes: Signal<Vec<Opt>>,
    #[prop(into)] mode: Signal<String>,
    #[prop(into)] on_mode: Callback<String>,
    /// The approval mode it starts in, none where that is not a choice.
    #[prop(into)]
    approvals: Signal<Option<ApprovalMode>>,
    #[prop(into)] on_approvals: Callback<ApprovalMode>,
) -> impl IntoView {
    let approving = move || {
        approvals.get().map(|held| {
            view! {
                <div class="session-options-option">
                    <SectionLabel text="Approvals" level=None/>
                    <span class="session-options-approvals"><ApprovalsChoice size=Size::Form value=held on_pick=on_approvals/></span>
                </div>
            }
        })
    };
    view! {
        <div class="session-options">
            <div class="session-options-option">
                <SectionLabel text="Model" level=None/>
                <ModelPicker choices=choices value=choice on_pick=on_choose open=picking on_open=on_picking/>
            </div>
            <div class="session-options-option">
                <SectionLabel text="Mode" level=None/>
                <Field id="mode" control=Control::Select options=modes value=mode on_change=on_mode/>
            </div>
            {approving}
        </div>
    }
}
