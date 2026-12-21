//! A settings pane's header: the entry's name, what kind it is and its state; Save and
//! Revert only once something changed; Delete, or the entry's own action, asks first, the
//! card staying open until the entry goes or showing what the server refused, and a card
//! dismissed staying dismissed; and
//! the pane's tabs, each naming how many of its settings are set or marking where it needs
//! attention.

use leptos::prelude::*;

use super::{Button, Confirm, Glyph, Size, Span, StateGlyph, Tab, TabAside, Tabs, Tag, Variant};

/// What a tab of the pane says beside its label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabNote {
    /// How many entries it holds.
    Count(u64),
    /// How many of its settings are set.
    Set(usize),
    /// Something there needs attention.
    Warn,
}

/// A group the schema names, and what its tab says beside the name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneTab {
    pub label: String,
    pub note: Option<TabNote>,
}

#[component]
pub fn SettingsPaneHeader(
    #[prop(into)] title: Signal<String>,
    #[prop(default = true)] mono: bool,
    #[prop(optional, into)] kind: Signal<Option<String>>,
    #[prop(optional, into)] status: Signal<Option<(Glyph, String)>>,
    #[prop(optional, into)] tag: MaybeProp<String>,
    #[prop(default = "New".to_owned(), into)] placeholder: String,
    /// A host's state.
    #[prop(optional, into)]
    health: Signal<Option<Glyph>>,
    /// The action that takes the entry away: Delete, unless it names its own.
    #[prop(default = "Delete".to_owned(), into)]
    action: String,
    /// The action's target when the title can show an unsaved name.
    #[prop(optional, into)]
    confirm_name: MaybeProp<String>,
    #[prop(optional, into)] confirm_text: MaybeProp<String>,
    #[prop(into)] dirty: Signal<bool>,
    #[prop(optional, into)] save_disabled: Signal<bool>,
    #[prop(default = true)] deletable: bool,
    #[prop(optional, into)] tabs: Signal<Vec<PaneTab>>,
    #[prop(optional, into)] tab: Signal<String>,
    /// Told the tab picked; a header with tabs has one.
    #[prop(optional, into)]
    on_tab: Option<Callback<String>>,
    #[prop(optional, into)] on_save: Option<Callback<()>>,
    #[prop(optional, into)] on_revert: Option<Callback<()>>,
    #[prop(optional, into)] on_delete: Option<Callback<()>>,
    /// What the server refused of the deletion last asked here: the card's, gone as the card
    /// is asked again or dismissed.
    #[prop(optional)]
    refused: Option<RwSignal<Option<String>>>,
    /// Whether the card is open, where its holder closes it as the deletion's answer is said
    /// elsewhere than in it.
    #[prop(optional)]
    deleting: Option<RwSignal<bool>>,
) -> impl IntoView {
    let refused = refused.unwrap_or_else(|| RwSignal::new(None));
    let deleting = deleting.unwrap_or_else(|| RwSignal::new(false));
    // A deletion asked and not yet answered: the card waits for the entry to go; a refusal
    // lets it be asked again.
    let sent = RwSignal::new(false);
    Effect::new(move |_| {
        if refused.with(Option::is_some) {
            sent.set(false);
        }
    });
    let ask = move |shown: bool| {
        refused.set(None);
        sent.set(false);
        deleting.set(shown);
    };
    let named = move || {
        let title = confirm_name.get().unwrap_or_else(|| title.get());
        if title.is_empty() {
            "this entry".to_owned()
        } else {
            title
        }
    };
    let shown = move || {
        let title = title.get();
        if title.is_empty() {
            placeholder.clone()
        } else {
            title
        }
    };
    let has_tabs = Signal::derive(move || tabs.with(|tabs| !tabs.is_empty()));
    let strip = Signal::derive(move || {
        (tabs.get().into_iter())
            .map(|tab| {
                let (count, note) = match tab.note {
                    Some(TabNote::Count(count)) => (Some(count), None),
                    Some(TabNote::Set(0)) | None => (None, None),
                    Some(TabNote::Set(set)) => {
                        (None, Some(TabAside::Words(Span::new(format!("{set} set")))))
                    }
                    Some(TabNote::Warn) => (None, Some(TabAside::Warn)),
                };
                Tab {
                    count,
                    note,
                    ..Tab::new(tab.label.clone(), tab.label)
                }
            })
            .collect::<Vec<_>>()
    });
    let confirm_id = {
        let action = action.clone();
        move || format!("{}-{}", action.to_lowercase(), super::slug(&named()))
    };
    let confirm_title = {
        let action = action.clone();
        move || format!("{action} {}?", named())
    };
    view! {
        <header class="settings-pane-header" class:settings-pane-header-ruled=move || !has_tabs.get()>
            <div class="settings-pane-header-line">
                <h2 class="settings-pane-header-title" class:settings-pane-header-mono=mono class:settings-pane-header-new=move || title.with(String::is_empty)>
                    {shown}
                </h2>
                {move || kind.get().map(|kind| view! { <span class="settings-pane-header-kind">{kind}</span> })}
                {move || health.get().map(|health| view! { <StateGlyph glyph=health word=true/> })}
                {move || status.get().map(|(glyph, text)| view! { <StateGlyph glyph=glyph text=text size=11/> })}
                {move || tag.get().map(|tag| view! { <Tag text=tag/> })}
                <span class="settings-pane-header-gap"></span>
                {move || dirty.get().then(|| view! {
                    <span class="settings-pane-header-save">
                        <Button label="Revert" variant=Variant::Neutral size=Size::Toolbar on_press=super::forward(on_revert)/>
                        <Button label="Save" variant=Variant::Primary size=Size::Toolbar disabled=save_disabled on_press=super::forward(on_save)/>
                    </span>
                })}
                {deletable.then(|| view! {
                    <Button
                        label=action.clone()
                        variant=Variant::Neutral
                        size=Size::Toolbar
                        on_press=move |()| ask(true)
                    />
                })}
            </div>
            {move || deleting.get().then(|| view! {
                <Confirm
                    id=untrack(confirm_id.clone())
                    title=Signal::derive(confirm_title.clone())
                    text=confirm_text
                    confirm=action.clone()
                    refused=refused
                    on_confirm=move |()| {
                        if sent.get_untracked() {
                            return;
                        }
                        sent.set(true);
                        if let Some(delete) = on_delete {
                            delete.run(());
                        }
                    }
                    on_cancel=move |()| ask(false)
                />
            })}
            {move || has_tabs.get().then(|| view! {
                <div class="settings-pane-header-tabs">
                    <Tabs tabs=strip active=tab on_pick=super::forward(on_tab) panel=false inset=8/>
                </div>
            })}
        </header>
    }
}
