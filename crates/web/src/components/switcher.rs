//! The shell owns the Ctrl+X leader and the one open switcher. Each screen supplies
//! just the actions available there, for as long as that screen is mounted.

use std::collections::HashMap;

use leptos::{html, portal::Portal, prelude::*};
use wasm_bindgen::{JsCast as _, closure::Closure, prelude::wasm_bindgen};
use web_sys::{
    Element, Event, EventTarget, HtmlElement, HtmlInputElement, HtmlTextAreaElement, KeyboardEvent,
    MouseEvent,
};

use crate::switcher::{Cursor, Entry};

use super::{Icon, IconName, Size, Tone, focus, in_path};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Shortcut(&'static str);

impl Shortcut {
    pub const WORKSPACE: Self = Self("g");
    pub const SESSION: Self = Self("s");
    pub const NEW: Self = Self("n");
    pub const ATTENTION: Self = Self("r");
    pub const SIDEBAR: Self = Self("b");
    pub const AGENT: Self = Self("a");
    pub const MODEL: Self = Self("m");
    pub const MODE: Self = Self("p");
    pub const APPROVALS: Self = Self("v");
    pub const PREV_AGENT: Self = Self("arrowup");
    pub const NEXT_AGENT: Self = Self("arrowdown");
    pub const PREV_TAB: Self = Self("arrowleft");
    pub const NEXT_TAB: Self = Self("arrowright");

    /// The most recently mounted handler for a key takes precedence while it lives.
    pub fn bind(self, action: impl Fn() + 'static) {
        let bindings = expect_context::<Shortcuts>().bindings;
        let binding: Binding = StoredValue::new_local(Box::new(action));
        bindings.update_value(|map| map.entry(self.0).or_default().push(binding));
        on_cleanup(move || {
            bindings.try_update_value(|map| {
                if let Some(stack) = map.get_mut(self.0) {
                    stack.retain(|&registered| registered != binding);
                }
            });
        });
    }

    pub fn keys(self) -> String {
        format!("Ctrl+X {}", self.0.to_ascii_uppercase())
    }

    pub fn hint(self, label: &str) -> String {
        format!("{label} · {}", self.keys())
    }
}

type Binding = StoredValue<Box<dyn Fn()>, LocalStorage>;
type Gate = StoredValue<Box<dyn Fn() -> bool>, LocalStorage>;

#[derive(Clone, Copy)]
pub(super) struct Shortcuts {
    pub main: NodeRef<html::Main>,
    armed: StoredValue<bool>,
    popup: NodeRef<html::Div>,
    bindings: StoredValue<HashMap<&'static str, Vec<Binding>>, LocalStorage>,
    open: RwSignal<Option<Open>, LocalStorage>,
}

struct Open {
    picker: Gate,
    anchor: Option<Element>,
    previous: Option<HtmlElement>,
}

impl Shortcuts {
    fn in_popup(self, target: &Element) -> bool {
        self.popup
            .get_untracked()
            .is_some_and(|panel| panel.contains(Some(target)))
    }

    pub(super) fn dismiss(self) {
        self.armed.set_value(false);
        let Some(open) = self.open.try_update(Option::take).flatten() else {
            return;
        };
        if let Some(previous) = open.previous
            && previous.is_connected()
            && document()
                .active_element()
                .is_none_or(|element| element.tag_name() == "BODY" || self.in_popup(&element))
        {
            focus(&previous);
        }
        self.popup.set(None);
    }
}

// At document capture the editor's host is the target. Chromium reports a selection
// inside its shadow root as collapsed on the document.
#[wasm_bindgen(inline_js = "export function selection(target) { \
    return target.shadowRoot?.getSelection?.() ?? window.getSelection(); }")]
extern "C" {
    fn selection(target: &Element) -> Option<web_sys::Selection>;
}

// A selection in a native editor need not be part of the document selection.
fn has_selection(target: &Element) -> bool {
    if let Some(input) = target.dyn_ref::<HtmlInputElement>()
        && input.selection_start().ok() != input.selection_end().ok()
    {
        return true;
    }
    if let Some(area) = target.dyn_ref::<HtmlTextAreaElement>()
        && area.selection_start().ok() != area.selection_end().ok()
    {
        return true;
    }
    selection(target).is_some_and(|selection| !selection.is_collapsed())
}

// Capture before the focused control can interpret the second key (notably an arrow).
fn capture(target: &EventTarget, name: &'static str, action: impl Fn(Event) + 'static) {
    let callback = Closure::<dyn Fn(Event)>::new(action);
    let _ = target.add_event_listener_with_callback_and_bool(
        name,
        callback.as_ref().unchecked_ref(),
        true,
    );
    let held = StoredValue::new_local((target.clone(), callback));
    on_cleanup(move || {
        held.with_value(|(target, callback)| {
            let _ = target.remove_event_listener_with_callback_and_bool(
                name,
                callback.as_ref().unchecked_ref(),
                true,
            );
        })
    });
}

/// Install once inside the signed-in shell, before registering actions.
pub fn install_shortcuts() {
    let armed = StoredValue::new(false);
    let shortcuts = Shortcuts {
        armed,
        main: NodeRef::new(),
        popup: NodeRef::new(),
        bindings: StoredValue::new_local(HashMap::new()),
        open: RwSignal::new_local(None),
    };
    provide_context(shortcuts);
    capture(&document(), "keydown", move |event| {
        let event: KeyboardEvent = event.unchecked_into();
        if event.default_prevented() || event.is_composing() {
            return;
        }
        if !event.ctrl_key() && !armed.get_value() && shortcuts.open.with_untracked(Option::is_none)
        {
            return;
        }
        let key = event.key().to_ascii_lowercase();
        if key == "x"
            && event.ctrl_key()
            && !event.shift_key()
            && !event.alt_key()
            && !event.meta_key()
        {
            let target = event_target::<Element>(&event);
            if has_selection(&target) || in_path::<web_sys::HtmlDialogElement>(&event) {
                armed.set_value(false);
                return;
            }
            armed.set_value(true);
        } else if (armed.get_value()
            || key == "escape" && shortcuts.open.with_untracked(Option::is_some))
            && !matches!(key.as_str(), "control" | "alt" | "meta" | "shift")
        {
            shortcuts.dismiss();
            if let Some(binding) = shortcuts
                .bindings
                .with_value(|map| map.get(key.as_str())?.last().copied())
            {
                untrack(|| binding.with_value(|action| action()));
            }
        } else {
            return;
        }
        event.prevent_default();
        event.stop_propagation();
    });
    capture(&document(), "click", move |event| {
        armed.set_value(false);
        if shortcuts.open.with_untracked(|open| {
            let Some(open) = open else { return false };
            let target = event_target::<Element>(&event);
            !shortcuts.in_popup(&target)
                && open
                    .anchor
                    .as_ref()
                    .is_none_or(|anchor| !anchor.contains(Some(&target)))
        }) {
            shortcuts.dismiss();
        }
    });
}

/// A picker opened by its button, or over the content if it has a shortcut.
#[derive(Clone, Copy)]
pub struct SwitcherHandle {
    key: Option<Shortcut>,
    shortcuts: Shortcuts,
    allowed: Gate,
}

impl SwitcherHandle {
    /// Keep a picker's order and the defaults it is editing stable until it closes.
    pub fn picking() -> Signal<bool> {
        let shortcuts = expect_context::<Shortcuts>();
        Signal::derive(move || shortcuts.open.with(Option::is_some))
    }

    pub fn new(key: Shortcut) -> Self {
        Self::when(key, || true)
    }

    pub fn when(key: Shortcut, allowed: impl Fn() -> bool + 'static) -> Self {
        Self::make(Some(key), allowed)
    }

    pub fn anchored() -> Self {
        Self::make(None, || true)
    }

    fn make(key: Option<Shortcut>, allowed: impl Fn() -> bool + 'static) -> Self {
        let handle = Self {
            key,
            shortcuts: expect_context(),
            allowed: StoredValue::new_local(Box::new(allowed)),
        };
        if let Some(key) = key {
            key.bind(move || handle.show(None));
        }
        on_cleanup(move || handle.close());
        handle
    }

    pub fn hint(self, title: &str) -> String {
        self.key
            .map_or_else(|| title.to_owned(), |key| key.hint(title))
    }

    pub fn is_open(self) -> bool {
        self.shortcuts.open.try_with(|open| {
            open.as_ref()
                .is_some_and(|open| open.picker == self.allowed)
        }) == Some(true)
    }

    pub fn close(self) {
        if untrack(|| self.is_open()) {
            self.shortcuts.dismiss();
        }
    }

    /// Use a capture listener so `currentTarget` is the trigger itself.
    pub fn toggle(self, event: MouseEvent) {
        if untrack(|| self.is_open()) {
            self.close();
        } else if let Some(anchor) = event.current_target() {
            self.show(Some(anchor.unchecked_into()));
        }
    }

    fn allowed(self) -> bool {
        untrack(|| self.allowed.with_value(|allowed| allowed()))
    }

    fn show(self, anchor: Option<Element>) {
        if self.allowed() {
            self.shortcuts.open.set(Some(Open {
                picker: self.allowed,
                anchor,
                previous: document()
                    .active_element()
                    .and_then(|element| element.dyn_into().ok()),
            }));
        }
    }
}

/// Each row names the choice to return, independently of its words or position.
pub struct SwitchItem<K> {
    entry: Entry<K>,
    pinned: bool,
    content: AnyView,
}

impl<K> SwitchItem<K> {
    pub fn new(
        key: K,
        search: impl AsRef<str>,
        current: bool,
        content: impl IntoView + 'static,
    ) -> Self {
        Self {
            entry: Entry::new(key, search.as_ref(), current),
            pinned: false,
            content: content.into_any(),
        }
    }

    pub fn pinned(mut self) -> Self {
        self.pinned = true;
        self
    }
}

#[component]
pub fn Switcher<K: Clone + Eq + Send + Sync + 'static>(
    handle: SwitcherHandle,
    #[prop(into)] title: Signal<String>,
    items: impl Fn() -> Vec<SwitchItem<K>> + 'static,
    #[prop(into)] on_pick: Callback<K>,
    #[prop(optional, into)] header: ViewFn,
) -> impl IntoView {
    let items = StoredValue::new_local(items);
    let header = StoredValue::new(header);
    let rows = move || items.with_value(|read| read());
    move || {
        handle.is_open().then(|| {
            view! { <Portal>{popup(handle, title, header.get_value(), rows, on_pick)}</Portal> }
        })
    }
}

#[derive(Clone, Copy)]
struct Options {
    list: NodeRef<html::Div>,
    pinned: StoredValue<Option<usize>>,
    matches: RwSignal<Vec<usize>>,
    highlight: Callback<usize>,
    pick: Callback<usize>,
    active: RwSignal<Option<usize>>,
}

impl Options {
    fn id(index: usize) -> String {
        format!("switcher-option-{index}")
    }

    fn button(index: usize) -> Option<HtmlElement> {
        document()
            .get_element_by_id(&Self::id(index))?
            .dyn_into()
            .ok()
    }

    fn room(self) -> Option<(web_sys::HtmlDivElement, i32)> {
        let list = self.list.get_untracked()?;
        let pinned = self
            .pinned
            .get_value()
            .and_then(Self::button)
            .map_or(0, |row| row.client_height());
        Some((list, pinned))
    }

    fn reveal(self, next: Option<usize>) {
        let (Some((list, pinned)), Some(row)) = (self.room(), next.and_then(Self::button)) else {
            return;
        };
        let top = row.offset_top() - pinned;
        let bottom = row.offset_top() + row.offset_height() - list.client_height();
        if next == Some(0) {
            list.set_scroll_top(0);
        } else if top < list.scroll_top() {
            list.set_scroll_top(top);
        } else if bottom > list.scroll_top() {
            list.set_scroll_top(bottom);
        }
    }

    // A workspace and a session with a second line take more room than a single label.
    fn page(self, rows: &[usize], mut at: usize, direction: isize) -> usize {
        let Some((list, pinned)) = self.room() else {
            return at;
        };
        let mut room = list.client_height() - pinned;
        let start = at;
        while let Some(next) = at.checked_add_signed(direction).filter(|&i| i < rows.len()) {
            let Some(row) = Self::button(rows[next]) else {
                break;
            };
            room -= row.offset_height();
            if room < 0 && at != start {
                break;
            }
            at = next;
        }
        at
    }

    fn navigate(self, event: KeyboardEvent, handle: SwitcherHandle) {
        if event.is_composing() {
            return;
        }
        let key = event.key();
        if key == "Tab" {
            handle.close();
            return;
        }
        self.matches.with_untracked(|rows| {
            let Some(index) = self.active.get_untracked() else {
                return;
            };
            let Ok(at) = rows.binary_search(&index) else {
                return;
            };
            let next = match key.as_str() {
                "ArrowUp" => (at + rows.len() - 1) % rows.len(),
                "ArrowDown" => (at + 1) % rows.len(),
                "Home" => 0,
                "End" => rows.len() - 1,
                "PageUp" => self.page(rows, at, -1),
                "PageDown" => self.page(rows, at, 1),
                "Enter" => {
                    event.prevent_default();
                    self.pick.run(index);
                    return;
                }
                _ => return,
            };
            event.prevent_default();
            self.highlight.run(rows[next]);
            self.reveal(Some(rows[next]));
        });
    }
}

fn popup<K: Clone + Eq + Send + Sync + 'static>(
    handle: SwitcherHandle,
    title: Signal<String>,
    header: ViewFn,
    items: impl Fn() -> Vec<SwitchItem<K>> + Send + 'static,
    on_pick: Callback<K>,
) -> impl IntoView {
    let panel = NodeRef::<html::Div>::new();
    let input = NodeRef::<html::Input>::new();
    let list = NodeRef::<html::Div>::new();
    let cursor = StoredValue::new(Cursor::<K>::default());
    let matches = RwSignal::new(Vec::new());
    let active = RwSignal::new(None);
    let selected = Selector::new(move || active.get());
    let options = Options {
        list,
        pinned: StoredValue::new(None),
        matches,
        active,
        pick: Callback::new(move |index| {
            let key = cursor.with_value(|cursor| cursor.key(index));
            handle.close();
            if handle.allowed() {
                on_pick.run(key);
            }
        }),
        highlight: Callback::new(move |index: usize| {
            if active.get_untracked() != Some(index) {
                cursor.write_value().highlight(index);
                active.set(Some(index));
            }
        }),
    };
    let refresh = move |(visible, next)| {
        active.set(next);
        matches.set(visible);
    };
    let agent = handle.key == Some(Shortcut::AGENT);
    let anchor = handle
        .shortcuts
        .open
        .with_untracked(|open| open.as_ref()?.anchor.clone());
    let local = anchor.is_some();
    let rows = move || {
        let items = items();
        let mut pinned = None;
        let mut entries = Vec::with_capacity(items.len());
        let rows = items.into_iter().enumerate().map(|(index, item)| {
            if item.pinned { pinned = Some(index); }
            let current = item.entry.current;
            entries.push(item.entry);
            let selected = selected.clone();
            view! {
                <button type="button" id=Options::id(index) role="option" tabindex="-1"
                    class:switcher-pinned=item.pinned
                    aria-current=current.then_some("true")
                    aria-selected=move || selected.selected(&Some(index)).to_string()
                    hidden=move || matches.with(|rows| rows.binary_search(&index).is_err())
                    on:pointermove=move |_| options.highlight.run(index)
                    on:mousedown=move |event| event.prevent_default()
                    on:click=move |_| options.pick.run(index)>
                    {item.content}
                    {(current && !agent).then(|| view!{<Icon icon=IconName::Check tone=Tone::Accent size=Size::Row/>})}
                </button>
            }
        }).collect_view();
        options.pinned.set_value(pinned);
        refresh(cursor.write_value().replace(entries));
        rows
    };
    panel.on_load(move |element| {
        position(handle, &element, anchor);
        if let Some(input) = input.get_untracked() {
            focus(&input);
        }
    });
    Effect::new(move |_| {
        matches.track();
        options.reveal(active.get_untracked());
    });
    let kind = match handle.key {
        Some(Shortcut::AGENT) => "agent",
        Some(Shortcut::WORKSPACE) => "workspace",
        Some(Shortcut::SESSION) => "session",
        _ => "choice",
    };
    view! {
        <div class="switcher-frame" data-sk-screen=(!local).then_some("true")
            class:switcher-local=local node_ref=panel>
            <div class="switcher" node_ref=handle.shortcuts.popup data-kind=kind>
                <div class="switcher-filter">
                    <svg aria-hidden="true" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5">
                        <circle cx="7" cy="7" r="5"/><path d="M11 11l3 3"/>
                    </svg>
                    <input node_ref=input role="combobox" aria-expanded="true" aria-autocomplete="list"
                        autocomplete="off" spellcheck="false" aria-controls="switcher-options"
                        aria-activedescendant=move || active.get().map(Options::id)
                        aria-label=title placeholder=move || format!("{}…", title.get())
                        on:input=move |event| {
                            refresh(cursor.write_value().search(&event_target_value(&event)));
                        }
                        on:keydown=move |event| options.navigate(event, handle)/>
                    <button type="button" aria-label="Cancel" on:click=move |_| handle.close()><kbd>"Esc"</kbd></button>
                </div>
                {header.run()}
                <div id="switcher-options" node_ref=list role="listbox" aria-label=title
                    style:--switcher-count=move || matches.with(Vec::len).to_string()>{rows}</div>
                {move || matches.with(Vec::is_empty).then(|| view!{<p role="status">"No matches"</p>})}
            </div>
        </div>
    }
}

// The portal escapes clipped panes. Center in the visible part of the content, not
// under the rail; a button instead gets the larger of the spaces above and below it.
fn position(handle: SwitcherHandle, panel: &HtmlElement, anchor: Option<Element>) {
    let target = anchor
        .clone()
        .or_else(|| handle.shortcuts.main.get_untracked().map(Into::into));
    let panel = panel.clone();
    let viewport = window().visual_viewport();
    let reposition = {
        let target = target.clone();
        let viewport = viewport.clone();
        move || {
            let Some(viewport) = viewport.as_ref() else {
                return;
            };
            let mut x = viewport.offset_left();
            let mut y = viewport.offset_top();
            let mut right = x + viewport.width();
            let mut bottom = y + viewport.height();
            let style = panel.style();
            if let Some(target) = &target {
                let rect = target.get_bounding_client_rect();
                if anchor.is_some() {
                    if rect.width() == 0. || rect.bottom() < y || rect.top() >= bottom {
                        handle.close();
                        return;
                    }
                    let down = bottom - rect.bottom() >= rect.top() - y;
                    let _ = style.set_property(
                        "justify-content",
                        if down { "flex-start" } else { "flex-end" },
                    );
                    if down {
                        y = rect.bottom() + 5.;
                    } else {
                        bottom = rect.top() - 5.;
                    }
                    let _ =
                        style.set_property("max-width", &format!("{}px", viewport.width() - 16.));
                    let width = f64::from(panel.offset_width());
                    x = if rect.left() + width <= right - 8. {
                        rect.left()
                    } else {
                        rect.right() - width
                    };
                    x = x.min(right - width - 8.).max(viewport.offset_left() + 8.);
                } else {
                    x = x.max(rect.left());
                    y = y.max(rect.top());
                    right = right.min(rect.right());
                    bottom = bottom.min(rect.bottom());
                }
            }
            let _ = style.set_property("left", &format!("{x}px"));
            let _ = style.set_property("top", &format!("{y}px"));
            let _ = style.set_property("height", &format!("{}px", bottom - y));
            if anchor.is_none() {
                let _ = style.set_property("width", &format!("{}px", right - x));
            }
        }
    };
    reposition();
    let align = StoredValue::new_local(reposition);
    let update = move |_: Event| align.with_value(|place| place());
    capture(&window(), "resize", update);
    capture(&document(), "scroll", move |event| {
        if !event.target().is_some_and(|target| {
            target
                .dyn_ref::<Element>()
                .is_some_and(|element| element.id() == "switcher-options")
        }) {
            update(event);
        }
    });
    if let Some(viewport) = viewport {
        capture(&viewport, "resize", update);
        capture(&viewport, "scroll", update);
    }
    if let Some(target) = target {
        let resize = Closure::<dyn Fn()>::new(move || align.with_value(|place| place()));
        if let Ok(observer) = web_sys::ResizeObserver::new(resize.as_ref().unchecked_ref()) {
            observer.observe(&target);
            let held = StoredValue::new_local((observer, resize));
            on_cleanup(move || held.with_value(|(observer, _)| observer.disconnect()));
        }
    }
}
