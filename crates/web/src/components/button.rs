//! A button, or a link drawn as one where it goes somewhere: one filled per view, the
//! rest outlined, at one of the four control steps.

use leptos::{either::Either, prelude::*};

use super::{Icon, IconName, Size};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Variant {
    #[default]
    Primary,
    Secondary,
    Neutral,
    Chip,
    Danger,
    DangerSolid,
    Text,
    Ghost,
}

impl Variant {
    fn name(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
            Self::Neutral => "neutral",
            Self::Chip => "chip",
            Self::Danger => "danger",
            Self::DangerSolid => "danger-solid",
            Self::Text => "text",
            Self::Ghost => "ghost",
        }
    }

    /// Whether the button can stand pressed, as a toggle does.
    fn pressable(self) -> bool {
        matches!(self, Self::Neutral | Self::Chip | Self::Ghost)
    }

    /// Whether the button draws a ground of its own, which a hover does not cover.
    fn filled(self) -> bool {
        matches!(self, Self::Primary | Self::Chip | Self::DangerSolid)
    }
}

/// A button as a header, a notice, a step or a table row offers it: drawn by [`Button`] at
/// the step its holder draws its actions at.
#[derive(Clone, Default)]
pub struct Action {
    pub label: String,
    pub variant: Variant,
    pub icon: Option<IconName>,
    pub icon_end: Option<IconName>,
    pub icon_only: bool,
    pub href: Option<String>,
    /// Where its variant can stand pressed, whether it does, which may change.
    pub pressed: MaybeProp<bool>,
    pub disabled: bool,
    /// Left out on a narrow screen, where its holder offers it another way.
    pub wide: bool,
    /// Its own step, where it is not drawn at its holder's.
    pub size: Option<Size>,
    pub on_press: Option<Callback<()>>,
}

impl Action {
    pub fn new(label: impl Into<String>, variant: Variant) -> Self {
        Self {
            label: label.into(),
            variant,
            ..Self::default()
        }
    }

    pub fn button(self, size: Size) -> impl IntoView {
        let Action {
            label,
            variant,
            icon,
            icon_end,
            icon_only,
            href,
            pressed,
            disabled,
            wide,
            size: own,
            on_press,
        } = self;
        view! {
            <span class="button-action" class:button-action-wide=wide>
                <Button
                    label=label
                    variant=variant
                    size=own.unwrap_or(size)
                    icon=icon
                    icon_end=icon_end
                    icon_only=icon_only
                    href=href.map(Signal::from)
                    pressed=pressed
                    disabled=disabled
                    on_press=super::forward(on_press)
                />
            </span>
        }
    }
}

#[component]
pub fn Button(
    #[prop(into)] label: Signal<String>,
    #[prop(optional)] variant: Variant,
    #[prop(optional)] size: Size,
    #[prop(optional, into)] icon: Signal<Option<IconName>>,
    #[prop(optional, into)] icon_end: Signal<Option<IconName>>,
    /// The label is the icon's name and the button's tip, not shown.
    #[prop(optional)]
    icon_only: bool,
    /// Where the variant can stand pressed, whether it does.
    #[prop(optional, into)]
    pressed: MaybeProp<bool>,
    #[prop(optional, into)] disabled: Signal<bool>,
    /// Fills its row.
    #[prop(optional)]
    wide: bool,
    /// Where it goes, which may change: one with somewhere to go is drawn as a link, one
    /// without as a button.
    #[prop(optional_no_strip)]
    href: Option<Signal<String>>,
    /// A link to a file the browser saves rather than opens.
    #[prop(optional)]
    download: bool,
    /// A link the browser follows by loading its address as a new page, where the screen it
    /// leads to cannot be drawn in this one.
    #[prop(optional)]
    new_page: bool,
    /// Submits the form it is in.
    #[prop(optional)]
    submit: bool,
    #[prop(optional, into)] on_press: Option<Callback<()>>,
) -> impl IntoView {
    let icon_only = Signal::derive(move || icon_only && icon.with(Option::is_some));
    let pressed = move || pressed.get().filter(|_| variant.pressable());
    let on = move || pressed() == Some(true);
    let hover = move || (!on() && !variant.filled() && !disabled.get()).to_string();
    let class = move || {
        let mut class = format!("button button-{} button-{}", size.name(), variant.name());
        if on() {
            class.push_str(" button-pressed");
        }
        if wide {
            class.push_str(" button-wide");
        }
        if icon_only.get() {
            class.push_str(" button-icon-only");
        }
        class
    };
    let tip = move || icon_only.get().then(|| label.get());
    let inner = move || {
        view! {
            {move || icon.get().map(|icon| view! { <Icon icon=icon size=size/> })}
            {move || (!icon_only.get()).then(|| view! { <span>{label}</span> })}
            {move || icon_end.get().filter(|_| !icon_only.get()).map(|end| view! { <Icon icon=end size=10/> })}
        }
    };
    match href {
        Some(href) => Either::Left(view! {
            <a
                href=href
                download=download.then_some("")
                rel=new_page.then_some("external")
                aria-disabled=move || disabled.get().then_some("true")
                title=tip
                data-sk-hover=hover
                class=class
                on:click=move |_| {
                    if let Some(press) = on_press.filter(|_| !disabled.get_untracked()) {
                        press.run(());
                    }
                }
            >
                {inner()}
            </a>
        }),
        None => Either::Right(view! {
            <button
                type=if submit { "submit" } else { "button" }
                aria-pressed=move || pressed().map(|pressed| pressed.to_string())
                disabled=disabled
                title=tip
                data-sk-hover=hover
                class=class
                on:click=move |_| {
                    if let Some(press) = on_press {
                        press.run(());
                    }
                }
            >
                {inner()}
            </button>
        }),
    }
}
