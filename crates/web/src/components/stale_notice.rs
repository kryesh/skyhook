//! A save refused because what it saves over changed since it was read: the words saying so,
//! and, where its holder can take them now, the two ways a person settles it, writing the
//! save over what is there now or dropping it for what is there.

use leptos::prelude::*;

use super::{Action, Notice, NoticeTone, Variant};

#[component]
pub fn StaleNotice(
    said: String,
    #[prop(into)] on_overwrite: Callback<()>,
    #[prop(into)] on_reload: Callback<()>,
    /// Whether the two can be taken now, as a file read in part cannot be saved.
    #[prop(default = true)]
    offered: bool,
) -> impl IntoView {
    let actions = match offered {
        true => vec![
            Action {
                on_press: Some(on_overwrite),
                ..Action::new("Overwrite", Variant::Neutral)
            },
            Action {
                on_press: Some(on_reload),
                ..Action::new("Reload", Variant::Neutral)
            },
        ],
        false => Vec::new(),
    };
    view! { <Notice tone=NoticeTone::Warn lines=vec![said] actions=actions/> }
}
