//! The holder decides when approvals are a choice, and confirms a live change
//! before it would approve waiting requests.

use leptos::prelude::*;
use skyhook_display::interaction::ApprovalMode;

use super::{Icon, IconName, PickerButton, Shortcut, SwitchItem, Switcher, SwitcherHandle};

#[component]
pub fn ApprovalsChoice(
    value: ApprovalMode,
    #[prop(optional)] draft: bool,
    #[prop(into)] on_pick: Callback<ApprovalMode>,
) -> impl IntoView {
    let handle = SwitcherHandle::new(Shortcut::APPROVALS);
    let title = if draft {
        "Starting approvals"
    } else {
        "Session approvals · all viewers"
    };
    let items = move || {
        [ApprovalMode::Ask, ApprovalMode::Allow].into_iter().map(|mode| {
            let detail = mode.explanation(draft);
            SwitchItem::new(
                mode,
                format!("{} {detail}", mode.label()),
                value == mode,
                view! {
                    <Icon icon=IconName::Shield size=14/>
                    <span class="switcher-label">{mode.label()}<small class="approvals-choice-detail">{detail}</small></span>
                },
            )
        }).collect()
    };
    view! {
        <PickerButton handle title value=value.label()>
            <Icon icon=IconName::Shield size=14/>
            <span class="approvals-choice-label">"Approvals"</span>
            {value.label()}
        </PickerButton>
        <Switcher handle title items on_pick/>
    }
}
