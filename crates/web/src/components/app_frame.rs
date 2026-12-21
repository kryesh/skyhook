//! The workspace sidebar stays mounted so the same shortcuts, pickers and scroll
//! positions work beside the screen and in the drawer over it.

use leptos::{ev, html, prelude::*};
use leptos_router::hooks::use_url;

use crate::pages::shell::Navigation;

use super::{Icon, IconName, Shortcut, Wordmark, focus, rail::Rail, switcher::Shortcuts};

#[derive(Clone, Copy)]
pub(super) struct Sidebar {
    overlay: RwSignal<bool>,
    wide: RwSignal<bool>,
    drawer: RwSignal<bool>,
}

impl Sidebar {
    pub fn visible(self) -> bool {
        if self.overlay.get() {
            self.drawer.get()
        } else {
            self.wide.get()
        }
    }

    fn toggle(self) {
        let visible = if self.overlay.get_untracked() {
            self.drawer
        } else {
            self.wide
        };
        visible.update(bool::toggle);
    }

    pub fn show(self) {
        if !untrack(|| self.visible()) {
            self.toggle();
        }
    }

    pub fn dismiss(self) {
        if self.drawer.get_untracked() {
            self.drawer.set(false);
        }
    }
}

#[component]
pub fn SidebarToggle() -> impl IntoView {
    let sidebar = expect_context::<Sidebar>();
    let label = move || {
        if sidebar.visible() {
            "Hide sidebar"
        } else {
            "Show sidebar"
        }
    };
    view! {
        <button type="button" class="sidebar-toggle" data-sk-hover="true"
            title=move || Shortcut::SIDEBAR.hint(label()) aria-label=label
            aria-controls="workspace-sidebar" aria-expanded=move || sidebar.visible().to_string()
            on:click=move |_| sidebar.toggle()>
            <Icon icon=IconName::Sidebar size=17/>
        </button>
    }
}

#[component]
pub fn AppFrame(children: Children) -> impl IntoView {
    let navigation = expect_context::<Navigation>();
    let global = Memo::new(move |_| navigation.active.with(Option::is_none));
    let small = || {
        window()
            .match_media("(max-width: 900px)")
            .ok()
            .flatten()
            .is_some_and(|q| q.matches())
    };
    let sidebar = Sidebar {
        overlay: RwSignal::new(small()),
        wide: RwSignal::new(true),
        drawer: RwSignal::new(false),
    };
    provide_context(sidebar);
    Shortcut::SIDEBAR.bind(move || sidebar.toggle());
    let resize = window_event_listener(ev::resize, move |_| {
        let overlay = small();
        if overlay != sidebar.overlay.get_untracked() {
            sidebar.dismiss();
            sidebar.overlay.set(overlay);
        }
    });
    on_cleanup(move || resize.remove());
    let shortcuts = expect_context::<Shortcuts>();
    let main = shortcuts.main;
    let frame = NodeRef::<html::Div>::new();
    Effect::new(move |_| {
        if let Some(element) = frame.get() {
            // Reveal before focusing so Escape reaches the drawer even on the opening click.
            element.set_hidden(!sidebar.visible());
            if sidebar.drawer.get() {
                focus(&element);
            }
        }
    });
    // Lift `inert` before notifying the mounted composer, including when
    // selecting the current address without changing history.
    let history = expect_context::<crate::page::History>();
    Effect::watch(
        move || history.selected.track(),
        move |_, _, _| {
            sidebar.dismiss();
            navigation.select();
        },
        false,
    );
    // Follow the router itself, including Back, Forward and notification visits.
    // The drawer is transient; navigating must not change the wide layout.
    let url = use_url();
    Effect::new(move |_| {
        url.track();
        shortcuts.dismiss();
        sidebar.dismiss();
    });
    view! {
        <div class="app-frame" class:app-frame-global=global class:app-frame-overlay=sidebar.overlay>
            <div class="app-frame-rail" id="workspace-sidebar" node_ref=frame tabindex="-1"
                on:keydown=move |event| if event.key() == "Escape" { sidebar.dismiss(); }>
                <div class="app-frame-scrim" on:click=move |_| sidebar.dismiss()></div>
                <Rail global/>
            </div>
            <main class="app-frame-main" node_ref=main inert=move || sidebar.drawer.get().then_some("")>
                <div class="app-frame-bar" hidden=move || sidebar.visible()><SidebarToggle/><Wordmark/></div>
                {children()}
            </main>
        </div>
    }
}
