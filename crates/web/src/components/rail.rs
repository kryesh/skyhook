//! The dock is present on every signed-in page. Only a workspace or Chats has a
//! second column, its own sessions, requests, history and start action.

use leptos::{html, prelude::*};
use skyhook_display::{WorkspaceScope, identity::HostName};
use wasm_bindgen::JsCast;

use super::{
    HostLine, Icon, IconName, ProductBadge, ProductPicker, SessionRow, Shortcut, SidebarToggle,
    StateGlyph, SwitchItem, Switcher, SwitcherHandle, Tone, Wordmark, app_frame::Sidebar,
    session_glyph, session_row::keyed,
};
use crate::{
    listing::{
        Away, Detail, Line,
        dock::{Area, editing, with_product},
        moment::Moment,
    },
    pages::shell::{Held, Navigation, Place, Signed},
};

const RECENT: usize = 8;
const MANAGE_WORKSPACES: &str = "Manage workspaces";
const ADD_WORKSPACE: &str = "Add workspace";

fn initials(label: &str) -> String {
    let mut words = label
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty());
    let first = words.next().unwrap_or("?");
    match words.next() {
        Some(second) => first
            .chars()
            .take(1)
            .chain(second.chars().take(1))
            .collect::<String>(),
        None => first.chars().take(2).collect(),
    }
    .to_uppercase()
}

fn tile(area: &Area, label: &str) -> impl IntoView + use<> {
    let hue = label
        .chars()
        .fold(0, |hue, c| (hue * 91 + u32::from(c)) % 360);
    let tint = (area != &Area::Chats).then(|| format!("oklch(82% .115 {hue})"));
    let mark = match area {
        Area::Chats => view! { <Icon icon=IconName::Chat size=20/> }.into_any(),
        _ => initials(label).into_any(),
    };
    view! { <span class="rail-tile" aria-hidden="true" style:--tile-tint=tint>{mark}</span> }
}

fn location(area: &Area, place: &Place) -> String {
    match area {
        Area::Sessions(WorkspaceScope::Host { host, path }) => {
            let name = place
                .host
                .clone()
                .unwrap_or_else(|| HostLine::key_of(*host));
            format!("{name} · {path}")
        }
        _ => "No workspace".into(),
    }
}

fn waiting(place: &Place) -> Option<String> {
    (place.waiting != 0).then(|| format!("{} waiting", place.waiting))
}

// Only move the selected row's list, not the surrounding page or rail.
fn reveal(row: web_sys::Element, current: Memo<bool>) {
    let sidebar = expect_context::<Sidebar>();
    let detail = expect_context::<Held>().detail;
    Effect::new(move |_| {
        if current.get() && sidebar.visible() {
            detail.track();
            let row = row.clone();
            request_animation_frame(move || {
                let Some(list) = row.parent_element() else {
                    return;
                };
                let bounds = list.get_bounding_client_rect();
                let row = row.get_bounding_client_rect();
                let shift =
                    (row.top() - bounds.top()).min(0.0) + (row.bottom() - bounds.bottom()).max(0.0);
                if shift != 0.0 {
                    list.set_scroll_top(list.scroll_top() + shift.round() as i32);
                }
            });
        }
    });
}

#[component]
fn DockItem(area: Area, select: Callback<Area>) -> impl IntoView {
    let nav = expect_context::<Navigation>();
    let area = StoredValue::new(area);
    let selected = Memo::new(move |_| {
        area.with_value(|key| nav.active.with(|active| active.as_ref() == Some(key)))
    });
    let place = Memo::new(move |_| {
        area.with_value(|key| nav.places.with(|places| places.get(key).cloned()))
    });
    let title = move || {
        place.with(|place| {
            let place = place.as_ref()?;
            let location = area.with_value(|area| location(area, place));
            let count = waiting(place).map_or_else(String::new, |count| format!(" · {count}"));
            Some(format!("{} · {location}{count}", place.label))
        })
    };
    let label = Memo::new(move |_| place.with(|place| place.as_ref().map(|p| p.label.clone())));
    view! {
        <button type="button" class="rail-place" use:reveal=selected aria-current=move || selected.get().then_some("true")
            title=title aria-label=title on:click=move |_| select.run(area.get_value())>
            {move || label.get().map(|label| area.with_value(|area| tile(area, &label)))}
            <span class="rail-clip">{label}</span>
            {move || place.with(|place| {
                let count = place.as_ref()?.waiting;
                (count != 0).then(|| view! { <span class="rail-counter">{count}</span> })
            })}
        </button>
    }
}

#[component]
fn Scope(go: Callback<String>) -> impl IntoView {
    let nav = expect_context::<Navigation>();
    let held = expect_context::<Held>();
    let location = move || {
        let item = nav.current.get()?;
        let host = item.host;
        let name = Memo::new(move |_| {
            nav.places
                .with(|places| places.get(&nav.active.get()?)?.host.clone())
        });
        let machine = move || name.get().unwrap_or_else(|| HostLine::key_of(host));
        let away = move || match held.away.with(|away| away.get(&host).copied()) {
            Some(Away::Revoked) => Some("Revoked"),
            Some(Away::Offline) => Some("Offline"),
            None if name.with(Option::is_none) => Some("Unavailable"),
            None => None,
        };
        let manage = move || {
            format!(
                "{} · {} · Manage host",
                machine(),
                away().unwrap_or("Online")
            )
        };
        let href = format!("settings/machines/{}", HostLine::key_of(host));
        let edit = editing(&item);
        let edit_label = format!("Edit workspace: {}", item.path);
        Some(view! {
            <div class="rail-location">
                <h2>
                    <a href=href title=manage aria-label=manage>
                        <span class="rail-host-dot" class:rail-away=move || away().is_some()></span>
                        <span class="rail-clip">{machine}</span>
                    </a>
                </h2>
                <a class="rail-edit" href=edit title="Edit workspace" aria-label=edit_label>
                    <span class="rail-clip" title=item.path>{item.path.clone()}</span>
                    <Icon icon=IconName::Edit size=13/>
                </a>
            </div>
        })
    };
    let current = Memo::new(move |_| {
        held.shown(|row| row.product.clone())
            .or_else(|| nav.product.get())
    });
    let action = move || {
        let href = nav.create.get()?;
        let area = nav.active.get()?;
        let label = area.collection().create.label;
        let (href, picker) = match area {
            Area::Chats => (href, None),
            Area::Sessions(_) => {
                let link = with_product(&href, &current.get()?);
                let picker = view! {
                    <ProductPicker compact=true offered=held.offered value=current
                        on_pick=move |product: HostName| go.run(with_product(&href, &product))/>
                };
                (link, Some(picker))
            }
        };
        let destination = href.clone();
        Shortcut::NEW.bind(move || go.run(destination.clone()));
        Some(view! {
            <div class="rail-create">
                <a class="rail-new" href=href title=Shortcut::NEW.hint(label)>
                    <span class="rail-plus"><Icon icon=IconName::Plus size=13/></span>
                    {label}
                </a>
                {picker}
            </div>
        })
    };
    view! {
        <div class="rail-scope">
            {location}
            {action}
        </div>
    }
}

fn request(line: Signal<Line>, nav: Navigation, held: Held) -> impl IntoView {
    let detail = line.with_untracked(|line| line.detail);
    let words = Memo::new(move |_| line.with(|line| line.shown.words(held.now.get())));
    let title = move || line.with(|line| line.title.clone());
    view! {
        <a class="rail-request" href=detail.to_string() title=move || format!("{} · {}", title(), words.get())
            aria-current=move || (held.detail.get() == Some(detail)).then_some("page")
            on:click:capture=move |event| {
                if crate::page::follows(&event) && held.detail.get_untracked() == Some(detail) { nav.reveal.notify(); }
            }>
            <Icon icon=IconName::Diamond tone=Tone::Warn size=10/>
            <span class="rail-request-text"><strong class="rail-clip">{words}</strong><small class="rail-clip">{title}</small></span>
            <time>{move || line.with(|line| line.shown.short(held.now.get()))}</time>
        </a>
    }
}

#[component]
fn Local() -> impl IntoView {
    let nav = expect_context::<Navigation>();
    let held = expect_context::<Held>();
    let needs = Memo::new(move |_| nav.needs.with(Vec::len));
    let requests = keyed(nav.needs.into(), move |line| request(line, nav, held));
    let list = NodeRef::<html::Div>::new();
    let expanded = RwSignal::new(true);
    let sidebar = expect_context::<Sidebar>();
    Shortcut::ATTENTION.bind(move || {
        if needs.get_untracked() == 0 {
            return;
        }
        sidebar.show();
        expanded.set(true);
        request_animation_frame(move || {
            if let Some(first) = list
                .get_untracked()
                .and_then(|list| list.first_element_child())
            {
                let _ = first.unchecked_into::<web_sys::HtmlElement>().focus();
            }
        });
    });
    let pinned = Memo::new(move |_| {
        nav.local.with(|lines| {
            nav.pinned.with(|pins| {
                lines
                    .iter()
                    .filter(|line| pins.contains(&line.detail.id))
                    .cloned()
                    .collect::<Vec<_>>()
            })
        })
    });
    let recent = Memo::new(move |_| {
        nav.local.with(|lines| {
            nav.pinned.with(|pins| {
                let mut recent: Vec<_> = lines
                    .iter()
                    .filter(|line| !pins.contains(&line.detail.id))
                    .take(RECENT)
                    .cloned()
                    .collect();
                // Opening an older session from History must leave its pin action reachable.
                if let Some(current) = held.detail.get()
                    && !pins.contains(&current.id)
                    && !recent.iter().any(|line| line.detail == current)
                    && let Some(line) = lines.iter().find(|line| line.detail == current)
                {
                    recent.truncate(RECENT - 1);
                    recent.push(line.clone());
                }
                recent
            })
        })
    });
    let rows = move |lines: Memo<Vec<Line>>, pinned| {
        keyed(lines.into(), move |line| {
            let detail = line.with_untracked(|line| line.detail);
            let current = Memo::new(move |_| held.detail.get() == Some(detail));
            let pin = if pinned { "Unpin" } else { "Pin" };
            let title = move || line.with(|line| format!("{pin} {}", line.title));
            view! {
                <div class="rail-row" use:reveal=current>
                    <SessionRow line now=held.now current/>
                    <button type="button" class="rail-pin" title=title aria-label=title
                        on:click=move |_| nav.pin(detail.id)><Icon icon=IconName::Pin size=14/></button>
                </div>
            }
        })
    };
    let history = move || nav.active.get().map(|area| area.history());
    view! {
        <section class="rail-attention" hidden=move || needs.get() == 0>
            <button type="button" class="rail-heading" title=Shortcut::ATTENTION.hint(Moment::Needs.words())
                aria-expanded=move || expanded.get().to_string() on:click=move |_| expanded.update(bool::toggle)>
                <Icon icon=IconName::Bell tone=Tone::Warn size=15/>{Moment::Needs.words()}<span class="rail-count">{needs}</span>
                <Icon icon=Signal::derive(move || if expanded.get() { IconName::ChevronDown } else { IconName::ChevronRight }) size=11/>
            </button>
            <div class="rail-requests" node_ref=list aria-live="polite" hidden=move || !expanded.get()>{requests}</div>
        </section>
        <div class="rail-history">
            <h2 class="rail-heading" hidden=move || pinned.with(Vec::is_empty)><Icon icon=IconName::Pin size=13/>"Pinned"</h2>
            {rows(pinned, true)}
            <h2 class="rail-heading">"Recent"
                <a href=history aria-current=move || nav.at.with(|at| nav.active.with(|area| (area.as_ref()?.collection().path == at).then_some("page")))>
                    <Icon icon=IconName::Clock size=14/>"History"
                </a>
            </h2>
            {rows(recent, false)}
        </div>
    }
}

#[component]
fn Footer() -> impl IntoView {
    let signed = expect_context::<Signed>();
    let link = expect_context::<Held>().link;
    let at = expect_context::<Navigation>().at;
    let name = Memo::new(move |_| signed.nickname.get().unwrap_or_else(|| signed.name.clone()));
    let connected = move || link.0.with(Option::is_some);
    let title = move || {
        let status = if connected() {
            "Connected"
        } else {
            "Reconnecting"
        };
        format!("Your account · {} · {status}", name.get())
    };
    let account = "settings/account";
    let section = move |href: &'static str, label: &'static str, icon| {
        let prefix = href.split('/').next().unwrap_or_default();
        view! {
            <a class="rail-section" href=href title=label aria-label=label
                aria-current=move || at.with(|at| (at.starts_with(prefix) && at != account).then_some("page"))>
                <Icon icon=icon size=14/><span class="rail-label">{label}</span>
            </a>
        }
    };
    view! {
        <footer class="rail-footer">
            <a class="rail-person" href=account title=title aria-label=title
                aria-current=move || at.with(|at| (at == account).then_some("page"))>
                <span class="rail-host-dot" class:rail-away=move || !connected()></span>
                <span class="rail-clip">{name}</span>
            </a>
            {section("docs", "Docs", IconName::Docs)}
            {section("settings/machines", "Settings", IconName::Settings)}
        </footer>
    }
}

#[component]
pub(super) fn Rail(global: Memo<bool>) -> impl IntoView {
    let nav = expect_context::<Navigation>();
    let held = expect_context::<Held>();
    let history = expect_context::<crate::page::History>();
    let go = Callback::new(move |href: String| history.visit(&href));
    let select = Callback::new(move |area: Area| go.run(nav.home(&area)));
    let workspace = SwitcherHandle::new(Shortcut::WORKSPACE);
    let session = SwitcherHandle::when(Shortcut::SESSION, move || {
        nav.active.with_untracked(Option::is_some)
    });
    let areas = Memo::new(move |_| {
        nav.places.with(|places| {
            places
                .keys()
                .filter(|a| **a != Area::Chats)
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let workspaces = move || {
        let active = nav.active.get();
        let places = nav.places.read();
        let mut items: Vec<_> = places.iter().map(|(area, place)| {
            let detail = location(area, place);
            let label = place.label.clone();
            let item = SwitchItem::new(
                Some(area.clone()),
                format!("{label} {detail}"),
                active.as_ref() == Some(area),
                view! {
                    {tile(area, &label)}
                    <span class="switcher-label">{label}<small>{detail}</small></span>
                    {waiting(place).map(|text| view! { <span class="rail-count">{text}</span> })}
                },
            );
            if *area == Area::Chats { item.pinned() } else { item }
        }).collect();
        items.push(SwitchItem::new(
            None,
            MANAGE_WORKSPACES,
            false,
            view! { <Icon icon=IconName::Settings size=16/>{MANAGE_WORKSPACES} },
        ));
        items
    };
    let pick_workspace = move |area| match area {
        Some(area) => select.run(area),
        None => go.run("workspaces".to_owned()),
    };
    let sessions = move || {
        nav.local.with(|lines| {
            let current = held.detail.get();
            lines
                .iter()
                .map(|line| {
                    let row = line.detail;
                    let title = line.title.clone();
                    let state = line.shown.words(held.now.get_untracked());
                    SwitchItem::new(
                        row,
                        format!("{title} {} {state}", line.product),
                        current == Some(row),
                        view! {
                            <StateGlyph glyph=session_glyph(line.shown.standing) size=12/>
                            <span class="switcher-label">{title}<small>{state}</small></span>
                            {line.badge.clone().map(|badge| view! { <ProductBadge badge/> })}
                            <time>{line.shown.short(held.now.get_untracked())}</time>
                        },
                    )
                })
                .collect()
        })
    };
    let title = Signal::derive(move || match nav.current.get() {
        Some(item) => format!("Switch session in {}", item.label()),
        None if nav.active.get() == Some(Area::Chats) => "Switch chat".to_owned(),
        None => "Switch session".to_owned(),
    });
    view! {
        <nav class="rail" class:rail-global=global aria-label="Workspaces and sessions">
            <header class="rail-header">
                <Wordmark/>
                <SidebarToggle/>
            </header>
            <div class="rail-dock">
                <DockItem area=Area::Chats select/>
                <h2 class="rail-manage">"Workspaces"
                    <a href="workspaces" title=MANAGE_WORKSPACES aria-label=MANAGE_WORKSPACES
                        aria-current=move || nav.at.with(|at| at.starts_with("workspaces").then_some("page"))>
                        <Icon icon=IconName::Edit size=12/>
                    </a>
                    <a href="workspaces/new" title=ADD_WORKSPACE aria-label=ADD_WORKSPACE><Icon icon=IconName::Plus size=12/></a>
                </h2>
                <div class="rail-projects">
                    <For each=move || areas.get() key=Clone::clone let:area><DockItem area select/></For>
                </div>
            </div>
            <div class="rail-context" hidden=global><Scope go/><Local/></div>
            <Footer/>
        </nav>
        <Switcher handle=workspace title="Switch workspace" items=workspaces on_pick=pick_workspace/>
        <Switcher handle=session title=title items=sessions on_pick=move |row: Detail| go.run(row.to_string())/>
    }
}
