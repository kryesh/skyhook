//! A page's or a section's heading, its product's badge before it, its tag, its host's
//! state and its words beside it, and its actions at its end. A page's own header has a
//! narrow form: a tab screen's large title under the wordmark, its actions as icons and its
//! search under it; or a form pushed over the tabs, a bar with Cancel before its title.

use leptos::{either::EitherOf3, prelude::*};

use super::{
    Action, Badge, Button, Glyph, IconName, Input, ProductBadge, Size, StateGlyph, Tag, TagTone,
    Variant, Wordmark, narrow,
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

/// A list's search, shared by its header and filters; its holder owns the text.
#[derive(Clone, Copy)]
pub struct ListSearch {
    pub placeholder: &'static str,
    pub text: Signal<String>,
    pub on_text: Callback<String>,
}

#[component]
pub fn PageHeader(
    #[prop(into)] title: Signal<String>,
    #[prop(optional)] level: Level,
    #[prop(optional, into)] badge: MaybeProp<Badge>,
    #[prop(optional)] tag: Option<(String, TagTone)>,
    /// The state of the host it is the heading of.
    #[prop(optional, into)]
    health: Signal<Option<Glyph>>,
    #[prop(optional)] actions: Vec<Action>,
    /// The heading's id, which the section it heads is named by.
    #[prop(optional, into)]
    id: Option<String>,
    /// Narrow, the search under the title.
    #[prop(optional)]
    search: Option<ListSearch>,
    /// Narrow, where Cancel leaves a form for, which makes it a pushed screen's bar.
    #[prop(optional, into)]
    cancel: Option<String>,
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
                {move || health.get().map(|health| view! { <span class="page-header-health"><StateGlyph glyph=health word=true/></span> })}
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
                {search.map(|search| view! {
                    <div class="page-header-search">
                        <Input
                            kind="search"
                            value=search.text
                            placeholder=search.placeholder
                            size=Size::Toolbar
                            on_input=search.on_text
                        />
                    </div>
                })}
            </header>
        }
    };
    let pushed = move |id: Option<String>, cancel: String| {
        view! {
            <header class="page-header-pushed">
                <Button label="Cancel" variant=Variant::Text size=Size::Row href=Some(Signal::stored(cancel))/>
                <h1 id=id class="page-header-pushed-title">{title}</h1>
            </header>
        }
    };
    let narrow = narrow();
    (move || match (narrow.get(), cancel.clone()) {
        (false, _) => wide(id.clone(), actions.clone()).into_any(),
        (true, None) => tab(id.clone(), actions.clone()).into_any(),
        (true, Some(cancel)) => pushed(id.clone(), cancel).into_any(),
    })
    .into_any()
}
