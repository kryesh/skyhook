//! A secret the server shows its holder: masked until the eye shows it, copied, and
//! rotated once the person confirms.

use leptos::prelude::*;

use super::{Button, Confirm, CopyButton, IconName, Size, Variant, slug};

#[component]
pub fn SecretField(
    #[prop(into)] value: Signal<String>,
    #[prop(into)] label: String,
    /// It is masked; the eye asks `on_mask` to show or mask it.
    #[prop(into)]
    masked: Signal<bool>,
    #[prop(into)] on_mask: Callback<bool>,
    /// What rotating it does, which the confirmation says.
    #[prop(into)]
    rotating: String,
    #[prop(optional, into)] on_rotate: Option<Callback<()>>,
) -> impl IntoView {
    let confirming = RwSignal::new(false);
    // One dot for each character, in the same face, so showing it changes nothing but the
    // glyphs.
    let shown = move || match masked.get() {
        true => "•".repeat(value.with(|value| value.chars().count())),
        false => value.get(),
    };
    let eye = move || if masked.get() { "Show" } else { "Hide" }.to_owned();
    let eye_icon = move || {
        Some(if masked.get() {
            IconName::Eye
        } else {
            IconName::EyeOff
        })
    };
    let named = label.to_lowercase();
    let confirm_id = format!("{}-rotate", slug(&label));
    let rotate = move |()| {
        confirming.set(false);
        on_mask.run(true);
        if let Some(rotate) = on_rotate {
            rotate.run(());
        }
    };
    view! {
        <div class="secret-field">
            <div class="secret-field-box">
                <code class="secret-field-value">{shown}</code>
                <Button
                    label=eye
                    variant=Variant::Ghost
                    size=Size::Row
                    icon=eye_icon
                    icon_only=true
                    on_press=move |()| on_mask.run(!masked.get_untracked())
                />
                <CopyButton text=value/>
                <Button
                    label="Rotate"
                    variant=Variant::Ghost
                    size=Size::Row
                    icon=IconName::Rotate
                    icon_only=true
                    on_press=move |()| confirming.set(true)
                />
            </div>
            {move || confirming.get().then(|| view! {
                <Confirm
                    id=confirm_id.clone()
                    title=format!("Rotate {named}?")
                    text=rotating.clone()
                    confirm="Rotate"
                    on_confirm=rotate
                    on_cancel=move |()| confirming.set(false)
                />
            })}
        </div>
    }
}
