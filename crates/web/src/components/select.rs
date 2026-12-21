//! A field's choice, searched and picked in the shared switcher.

use leptos::prelude::*;

use super::{Edge, Icon, IconName, Size, SwitchItem, Switcher, SwitcherHandle};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opt<K> {
    pub value: K,
    pub label: String,
    pub left: bool,
    pub group: Option<String>,
    pub detail: Option<String>,
}

impl<K> Opt<K> {
    pub fn new(value: K, label: impl Into<String>) -> Self {
        Self {
            value,
            label: label.into(),
            left: false,
            group: None,
            detail: None,
        }
    }

    /// The option that leaves a field unset.
    pub fn left(value: K, label: impl Into<String>) -> Self {
        Self {
            left: true,
            ..Self::new(value, label)
        }
    }

    fn words(&self) -> String {
        match &self.detail {
            Some(detail) => format!("{} · {detail}", self.label),
            None => self.label.clone(),
        }
    }

    fn item(self, chosen: Option<&K>) -> SwitchItem<K>
    where
        K: Eq,
    {
        // Keep the group with each option even when search hides the start of a group.
        let mut search = self.words();
        if let Some(group) = &self.group {
            search.push(' ');
            search.push_str(group);
        }
        let current = Some(&self.value) == chosen;
        SwitchItem::new(
            self.value,
            search,
            current,
            view! {
                <span class="switcher-label select-option">
                    {self.group.map(|group| view! { <small>{group}</small> })}
                    {self.label}
                    {self.detail.map(|detail| view! { <small class="select-detail">{detail}</small> })}
                </span>
            },
        )
    }
}

#[component]
pub fn Select<K: Clone + Eq + Send + Sync + 'static>(
    #[prop(optional, into)] id: MaybeProp<String>,
    #[prop(optional, into)] label: MaybeProp<String>,
    #[prop(into)] options: Signal<Vec<Opt<K>>>,
    #[prop(optional, into)] value: MaybeProp<K>,
    /// Shown only on the button when no option matches.
    #[prop(optional, into)]
    placeholder: MaybeProp<String>,
    #[prop(optional)] size: Size,
    #[prop(optional, into)] mono: Signal<bool>,
    #[prop(optional, into)] edge: Signal<Edge>,
    #[prop(optional, into)] described: MaybeProp<String>,
    #[prop(optional, into)] disabled: Signal<bool>,
    #[prop(into)] on_change: Callback<K>,
) -> impl IntoView {
    let handle = SwitcherHandle::anchored();
    let title =
        Signal::derive(move || label.get().unwrap_or_else(|| "Choose an option".to_owned()));
    let shown = Memo::new(move |_| {
        let chosen = value.get();
        options.with(|options| {
            let option = options
                .iter()
                .find(|opt| Some(&opt.value) == chosen.as_ref());
            let text = option.map_or_else(|| placeholder.get().unwrap_or_default(), Opt::words);
            (
                text,
                options.is_empty() || disabled.get(),
                option.is_none_or(|option| option.left),
            )
        })
    });
    let text = move || shown.with(|(text, ..)| text.clone());
    let disabled = move || shown.with(|(_, disabled, _)| *disabled);
    Effect::new(move |_| {
        if disabled() {
            handle.close();
        }
    });
    let items = move || {
        let chosen = value.get();
        options
            .get()
            .into_iter()
            .map(|opt| opt.item(chosen.as_ref()))
            .collect()
    };
    let pick = move |next: K| {
        if value.with_untracked(|chosen| chosen.as_ref() != Some(&next)) {
            on_change.run(next);
        }
    };
    view! {
        <button
            type="button"
            id=id
            title=text
            aria-haspopup="listbox"
            aria-expanded=move || handle.is_open().to_string()
            aria-controls=move || handle.is_open().then_some("switcher-options")
            aria-invalid=move || (edge.get() != Edge::Plain).then_some("true")
            aria-describedby=described
            disabled=disabled
            class=move || format!("select control-{} {}", size.name(), edge.get().class())
            class:select-mono=mono
            class:select-left=move || shown.with(|(.., left)| *left)
            on:click:capture=move |event| handle.toggle(event)
        >
            <span class="picker-value">{text}</span>
            <Icon icon=IconName::ChevronDown size=10/>
        </button>
        <Switcher handle title items on_pick=pick/>
    }
}
