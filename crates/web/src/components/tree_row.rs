//! One row of a tree: what it names, opened by pressing it or leading where it links, and,
//! where it holds rows, the disclosure that shows them beside it, a tab stop of its own. A row that holds nothing keeps the disclosure's
//! width, so names at one depth line up. After the name: a short note, the actions the row
//! offers, and its state's mark last, so marks line up down the tree. A row being renamed
//! is its name's field until Enter gives the name or Escape keeps the one it had; what is
//! wrong with a name given shows under the field, which stays.

use leptos::prelude::*;

use super::tree_edits::RowEdits;
use super::{
    ChangeMark, Edge, FieldNote, Glyph, Icon, IconName, Input, Mark, Size, StateGlyph, Tone,
};

/// The id of the note under a field being renamed: one field is renamed at a time.
const REFUSED: &str = "tree-row-refused";

#[component]
pub fn TreeRow(
    #[prop(into)] title: Signal<String>,
    /// How deep in the tree it stands.
    #[prop(optional)]
    depth: usize,
    /// It holds rows, which `open` says are shown.
    #[prop(optional, into)]
    branch: Signal<bool>,
    #[prop(optional, into)] open: Signal<bool>,
    /// It names a directory, so its name is bold.
    #[prop(optional, into)]
    directory: Signal<bool>,
    /// It is the one picked.
    #[prop(optional, into)]
    marked: Signal<bool>,
    #[prop(optional)] mono: bool,
    /// Its name is secondary to the rows around it.
    #[prop(optional)]
    quiet: bool,
    /// Where its name leads, drawn as a link; without one, pressing it opens the row, and
    /// without `on_open` either its name is only shown.
    #[prop(optional_no_strip)]
    href: Option<String>,
    /// What it is of where the person is (`aria-current`): the page itself reads strongest.
    #[prop(optional, into)]
    current: Signal<Option<&'static str>>,
    /// A short note after the name, and its tone.
    #[prop(optional, into)]
    note: Signal<Option<(String, Tone)>>,
    /// Words after its note, such as whose it is.
    #[prop(optional, into)]
    aside: Signal<Option<String>>,
    /// What changed on disk compared with HEAD.
    #[prop(optional, into)]
    change: Signal<Option<Mark>>,
    /// Unsaved text, independent of what is already changed on disk.
    #[prop(optional, into)]
    unsaved: Signal<bool>,
    /// Its state's mark.
    #[prop(optional, into)]
    glyph: Signal<Option<Glyph>>,
    #[prop(optional_no_strip)] edits: Option<RowEdits>,
    #[prop(optional_no_strip)] on_open: Option<Callback<()>>,
    #[prop(optional_no_strip)] on_toggle: Option<Callback<bool>>,
) -> impl IntoView {
    let RowEdits {
        actions,
        asking,
        renaming,
        refused,
        rename,
        cancel,
        below,
    } = edits.unwrap_or_default();
    // A search result shows its path, but only the final name is edited.
    let original = move || {
        title.try_with_untracked(|path| path.rsplit('/').next().unwrap_or_default().to_owned())
    };
    let draft = RwSignal::new(String::new());
    Effect::new(move |_| {
        if renaming.get() {
            draft.set(original().unwrap_or_default());
        }
    });
    // A field leaving with its row, as a rename lands, gives nothing more.
    let commit = move |typed: String| {
        let Some(was) = original() else { return };
        let typed = typed.trim().to_owned();
        if typed.is_empty() || typed == was {
            if let Some(cancel) = cancel {
                cancel.try_run(());
            }
        } else if let Some(rename) = rename {
            rename.try_run(typed);
        }
    };
    let disclosure = move || {
        match branch.get() {
        true => view! {
            <button
                type="button"
                class="tree-row-toggle"
                aria-expanded=move || open.get().to_string()
                title=move || if open.get() { "Collapse" } else { "Expand" }
                data-sk-hover="true"
                on:click=move |_| {
                    if let Some(toggle) = on_toggle {
                        toggle.run(!open.get_untracked());
                    }
                }
            >
                <Icon icon=Signal::derive(move || if open.get() { IconName::ChevronDown } else { IconName::ChevronRight }) size=10/>
            </button>
        }
        .into_any(),
        false => view! { <span class="tree-row-toggle"></span> }.into_any(),
    }
    };
    let name = move || {
        match renaming.get() {
        true => view! {
            <span class="tree-row-rename">
                <Input
                    value=draft
                    placeholder="Name"
                    size=Size::Row
                    mono=mono
                    edge=Signal::derive(move || if refused.with(Option::is_some) { Edge::Refused } else { Edge::Plain })
                    described=Signal::derive(move || refused.with(Option::is_some).then(|| REFUSED.to_owned()))
                    autofocus=true
                    on_input=move |typed| draft.set(typed)
                    on_enter=Some(Callback::new(commit))
                    on_escape=cancel
                    on_blur=Some(Callback::new(commit))
                />
            </span>
        }
        .into_any(),
        false => {
            let inner = move || view! {
                <span class="tree-row-title">{title}</span>
                {move || (note.with(Option::is_some) || aside.with(Option::is_some)).then(|| view! { <span class="tree-row-gap"></span> })}
                {move || note.get().map(|(text, tone)| view! {
                    <span class="tree-row-note" style:color=tone.ink()>{text}</span>
                })}
                {move || aside.get().map(|text| view! { <span class="tree-row-aside">{text}</span> })}
            };
            let page = move || current.get() == Some("page");
            match (href.clone(), on_open) {
                (Some(href), _) => view! {
                    <a
                        href=href
                        class="tree-row-open"
                        class:tree-row-mono=mono
                        class:tree-row-quiet=quiet
                        class:tree-row-page=page
                        title=title
                        aria-current=move || current.get()
                        data-sk-hover=move || (!marked.get()).to_string()
                    >
                        {inner}
                    </a>
                }
                .into_any(),
                (None, Some(opened)) => view! {
                    <button
                        type="button"
                        class="tree-row-open"
                        class:tree-row-mono=mono
                        class:tree-row-quiet=quiet
                        class:tree-row-page=page
                        title=title
                        aria-current=move || current.get()
                        data-sk-hover=move || (!marked.get()).to_string()
                        on:click=move |_| opened.run(())
                    >
                        {inner}
                    </button>
                }
                .into_any(),
                (None, None) => view! {
                    <span class="tree-row-open tree-row-still" class:tree-row-mono=mono class:tree-row-quiet=quiet title=title>
                        {inner}
                    </span>
                }
                .into_any(),
            }
        }
    }
    };
    view! {
        <div
            class="tree-row"
            class:tree-row-directory=directory
            class:tree-row-marked=marked
            class:tree-row-asking=asking
            data-marked=move || marked.get().to_string()
            data-tree-row=depth
            style:--tree-row-depth=depth.to_string()
        >
            {disclosure}
            {name}
            {move || (!renaming.get()).then(|| {
                let actions = actions.get();
                (!actions.is_empty()).then(|| view! {
                    <span class="tree-row-actions">
                        {actions.into_iter().map(|action| action.button(Size::Row)).collect_view()}
                    </span>
                })
            })}
            {move || unsaved.get().then(|| view! { <span class="tree-row-glyph tree-row-unsaved" title="Unsaved" aria-label="Unsaved">"●"</span> })}
            {move || change.get().map(|mark| view! { <span class="tree-row-glyph"><ChangeMark mark=mark/></span> })}
            {move || glyph.get().map(|glyph| view! {
                <span class="tree-row-glyph"><StateGlyph glyph=glyph size=11/></span>
            })}
        </div>
        {move || renaming.get().then(|| refused.get()).flatten().map(|text| view! {
            <div class="tree-row-refused" style:--tree-row-depth=depth.to_string()>
                <FieldNote id=REFUSED text error=true/>
            </div>
        })}
        {below}
    }
}
