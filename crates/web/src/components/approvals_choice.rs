//! Whether a session's approvals are asked or allowed, as two segments: its holder owns the
//! choice and what picking one does.

use leptos::prelude::*;
use skyhook_display::interaction::ApprovalMode;

use super::{Segment, Segmented, Size};

#[component]
pub fn ApprovalsChoice(
    #[prop(into)] value: Signal<ApprovalMode>,
    #[prop(into)] on_pick: Callback<ApprovalMode>,
    #[prop(default = Size::Toolbar)] size: Size,
) -> impl IntoView {
    let options = vec![Segment::new("ask", "Ask"), Segment::new("allow", "Allow")];
    let value = Signal::derive(move || {
        match value.get() {
            ApprovalMode::Allow => "allow",
            ApprovalMode::Ask => "ask",
        }
        .to_owned()
    });
    let pick = move |value: String| {
        on_pick.run(match value.as_str() {
            "allow" => ApprovalMode::Allow,
            _ => ApprovalMode::Ask,
        })
    };
    view! { <Segmented size=size options=options value=value on_change=pick/> }
}
