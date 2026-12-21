//! A page heading switches to a title below the wordmark on phones.

use leptos::{either::EitherOf3, prelude::*};

use super::{
    Action, Badge, Button, IconName, ProductBadge, SidebarToggle, Size, Tag, TagTone, Variant,
    Wordmark, narrow,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Level {
    #[default]
    Page,
    /// The heading of what a page shows the detail of.
    Detail,
    Section,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::Detail => "detail",
            Self::Section => "section",
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Page => 1,
            Self::Detail => 2,
            Self::Section => 3,
        }
    }
}

#[component]
pub fn PageHeader(
    #[prop(into)] title: Signal<String>,
    #[prop(optional)] level: Level,
    #[prop(optional, into)] badge: MaybeProp<Badge>,
    #[prop(optional)] tag: Option<(String, TagTone)>,
    #[prop(optional)] actions: Vec<Action>,
    /// The heading's id, which the section it heads is named by.
    #[prop(optional, into)]
    id: Option<String>,
) -> impl IntoView {
    let wide = move |id: Option<String>, actions: Vec<Action>| {
        let heading = match level.rank() {
            1 => EitherOf3::A(view! { <h1 id=id class="page-header-title">{title}</h1> }),
            2 => EitherOf3::B(view! { <h2 id=id class="page-header-title">{title}</h2> }),
            _ => EitherOf3::C(view! { <h3 id=id class="page-header-title">{title}</h3> }),
        };
        let tag = tag.clone();
        view! {
            <header class=format!("page-header page-header-{}", level.name())>
                {move || badge.get().map(|badge| view! { <span class="page-header-badge"><ProductBadge badge/></span> })}
                {heading}
                {tag.map(|(text, tone)| view! { <Tag text=text tone=tone/> })}
                {(!actions.is_empty()).then(|| view! {
                    <span class="page-header-actions">
                        {actions.into_iter().map(|action| action.button(Size::Toolbar)).collect_view()}
                    </span>
                })}
            </header>
        }
    };
    if level != Level::Page {
        return wide(id, actions).into_any();
    }
    let tab = move |id: Option<String>, actions: Vec<Action>| {
        view! {
            <header class="page-header-tab">
                <div class="page-header-bar">
                    <SidebarToggle/>
                    <span class="page-header-wordmark"><Wordmark/></span>
                    {actions
                        .into_iter()
                        .map(|action| view! {
                            <Button
                                label=action.label
                                variant=Variant::Text
                                size=Size::Row
                                icon=action.icon.unwrap_or(IconName::Plus)
                                icon_only=true
                                href=action.href.map(Signal::from)
                                on_press=super::forward(action.on_press)
                            />
                        })
                        .collect_view()}
                </div>
                <div class="page-header-large">
                    <h1 id=id class="page-header-large-title">{title}</h1>
                </div>
            </header>
        }
    };
    let narrow = narrow();
    (move || {
        if narrow.get() {
            tab(id.clone(), actions.clone()).into_any()
        } else {
            wide(id.clone(), actions.clone()).into_any()
        }
    })
    .into_any()
}
