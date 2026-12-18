//! A session's header: its product's badge, its title, which a person renames in place, and
//! its id; what it waits on; the machine it runs on, that machine's state and load and the
//! directory there; how many view it; whether its approvals are asked or allowed; how its
//! screen is laid out; and its menu. A chat's header shows its title and the width
//! it is read at.

use leptos::prelude::*;
use leptos_router::{NavigateOptions, hooks::use_navigate};
use skyhook_display::interaction::ApprovalMode;
use skyhook_display::session::AgentActivity;
use skyhook_display::{HostId, Rename, SetApprovals, Shelter, Site};

use crate::components::{
    ApprovalsChoice, Button, Confirm, Glyph, HostLine, Icon, IconName, Input, PickerSheet,
    ProductBadge, Size, StateGlyph, Tone, Variant, host_glyph, narrow as narrow_screen,
    session_glyph as row_glyph,
};
use crate::conversation::asking;
use crate::draft::Choice;
use crate::listing::{Line, Standing};
use crate::pages::shell::Held;

use super::Shown;
use super::composer::{ContinueButton, choosers};

/// What is open of the header: the title being renamed, the menu, a confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Open {
    Nothing,
    Renaming(String),
    Menu,
    Deleting,
    Allowing,
}

#[component]
pub fn SessionHeader(deleting: RwSignal<bool>) -> impl IntoView {
    let held = expect_context::<Held>();
    let shown = expect_context::<Shown>();
    let live = shown.live;
    let writable = move || live.read_only.with(Option::is_none);
    let navigate = use_navigate();
    let open = RwSignal::new(Open::Nothing);
    let refused = RwSignal::new(None::<String>);
    // Why the action a confirmation asks before was refused, said inside it.
    let confirm_refused = RwSignal::new(None::<String>);
    // The menu stays while the confirmation it opened is asked, so focus goes back to it.
    let menu_shown = Memo::new(move |_| matches!(open.get(), Open::Menu | Open::Deleting));
    let detail = shown.detail;
    let collection = detail.collection();
    let title = Memo::new(move |_| {
        let listed = held.shown(|row| row.summary.title.as_ref().map(|title| title.text.clone()));
        listed.flatten().unwrap_or_else(|| collection.untitled())
    });
    crate::page::protect(move || {
        open.with(|open| matches!(open, Open::Renaming(text) if *text != title.get()))
    });
    let badge = Memo::new(move |_| {
        if shown.chat.get() {
            return None;
        }
        live.facts
            .with(|facts| facts.as_ref()?.catalog.profile.badge.clone())
    });
    let needs = move || {
        shown.pending.any.get().then(|| {
            view! {
                <Button
                    label=crate::conversation::standing::NEEDS_YOU
                    variant=Variant::Ghost size=Size::Toolbar icon=IconName::Diamond
                    pressed=Signal::derive(move || Some(shown.asks.expanded()))
                    on_press=move |()| shown.asks.toggle()
                />
            }
        })
    };
    let stopped = Memo::new(move |_| {
        if shown.pending.any.get() {
            return None;
        }
        live.snapshot.with(|snapshot| {
            let snapshot = snapshot.as_ref()?;
            let root = shown.root.get()?;
            match snapshot.activity.get(&root).map(|activity| &activity.state) {
                Some(AgentActivity::Stopped(failure)) => Some((
                    row_glyph(Standing::stopped(failure)),
                    skyhook_display::words::stopped(failure),
                )),
                _ => None,
            }
        })
    });
    let (site, host) = (shown.site, shown.host);
    let viewers = Memo::new(move |_| {
        live.snapshot
            .with(|s| s.as_ref().map_or(0, |s| s.views.viewers))
    });
    let approvals = Memo::new(move |_| live.snapshot.with(|s| s.as_ref()?.views.approvals));
    let waiting = Memo::new(move |_| {
        live.snapshot.with(|snapshot| {
            let Some(snapshot) = snapshot else {
                return Vec::new();
            };
            let declared = live.facts.with_untracked(|facts| {
                facts
                    .as_ref()
                    .map(|facts| facts.catalog.profile.capabilities.clone())
                    .unwrap_or_default()
            });
            let prompts = snapshot
                .views
                .prompts
                .iter()
                .map(|(id, asked)| (id, &**asked));
            let asked = (asking::approvals(prompts).into_iter()).flat_map(|(_, request)| {
                let from = live.name(&request.agent);
                (request.permissions.iter())
                    .map(|permission| (from.clone(), permission.sentence(&declared)))
                    .collect::<Vec<_>>()
            });
            asking::waiting(asked)
        })
    });
    let set_approvals = move |mode: ApprovalMode| {
        live.call(SetApprovals { mode }, refused, |_| {});
    };
    let pick_approvals = move |mode: ApprovalMode| match mode == ApprovalMode::Allow
        && !waiting.with_untracked(Vec::is_empty)
    {
        true => {
            confirm_refused.set(None);
            open.set(Open::Allowing);
        }
        false => set_approvals(mode),
    };
    let rename = move |text: String| {
        let title = Some(text.trim().to_owned()).filter(|text| !text.is_empty());
        live.call(Rename { title }, refused, move |reply| {
            if reply.is_some() && open.try_get_untracked() == Some(Open::Renaming(text)) {
                open.set(Open::Nothing);
            }
        });
    };
    let tasks = crate::page::Tasks::here();
    let delete = Callback::new(move |()| {
        if deleting.get_untracked() {
            return;
        }
        deleting.set(true);
        let navigate = navigate.clone();
        confirm_refused.set(None);
        tasks.spawn(async move {
            match crate::api::delete_session(detail.id).await {
                Ok(()) => navigate(&format!("/{}", collection.path), NavigateOptions::default()),
                Err(failure) => {
                    deleting.set(false);
                    confirm_refused.try_set(Some(failure.said()));
                }
            }
        });
    });
    // Whether the title is being renamed, apart from its text, so the box is built once
    // and typing in it changes only what it holds.
    let renaming = Memo::new(move |_| matches!(open.get(), Open::Renaming(_)));
    let renamed = Signal::derive(move || match open.get() {
        Open::Renaming(text) => text,
        _ => String::new(),
    });
    let heading = move || {
        match renaming.get() && writable() {
        true => view! {
            <span class="session-header-rename">
                <Input
                    value=renamed
                    size=Size::Toolbar
                    autofocus=true
                    on_input=move |text: String| open.set(Open::Renaming(text))
                    on_enter=Some(Callback::new(rename))
                    on_escape=Some(Callback::new(move |()| open.set(Open::Nothing)))
                />
            </span>
            <Button label="Cancel" variant=Variant::Ghost size=Size::Row icon=IconName::Close icon_only=true on_press=move |()| open.set(Open::Nothing)/>
        }
        .into_any(),
        false => view! {
            <h1 class="session-header-title">{title}</h1>
            {writable().then(|| view! {
                <Button label="Rename" variant=Variant::Ghost size=Size::Row icon=IconName::Edit icon_only=true on_press=move |()| open.set(Open::Renaming(title.get_untracked()))/>
            })}
        }
        .into_any(),
    }
    };
    let chip = move || {
        let site = site.get()?;
        let href = match &site {
            Site::Machine { machine, .. } => HostLine::key_of(HostId::Machine(*machine)),
            Site::Client { client, .. } => HostLine::key_of(HostId::Client(*client)),
            Site::Own | Site::Scratch | Site::Deleted(_) => return None,
        };
        // Named and placed as the session list says it; its host's state and load as the
        // hosts pushed tell them.
        let Shelter { name, path } = Shelter::of(&site);
        let host = host.get();
        let workspace = path.unwrap_or_default();
        let glyph = host
            .as_ref()
            .map_or(Glyph::Offline, |host| host_glyph(host.state));
        let load = host
            .as_ref()
            .and_then(|host| host.load.as_ref())
            .map(|load| format!("{}% CPU", load.cpu.percent()));
        Some(view! {
            <a href=format!("machines/{href}") data-sk-hover="true" class="session-header-machine">
                <StateGlyph glyph=glyph size=10/>
                <span class="session-header-machine-name">{name}</span>
                {load.map(|load| view! { <span class="session-header-machine-load">{load}</span> })}
                <span class="session-header-machine-path">{workspace}</span>
            </a>
        })
    };
    let approvals_control = ViewFn::from(move || {
        (move || {
            approvals.get().filter(|_| writable() && !shown.chat.get()).map(|mode| {
                view! {
                    <span class="session-header-approvals">
                        <span
                            class="session-header-approvals-label"
                            title="Until this session unloads, Allow approves pending and future calls without asking."
                        >"Session approvals · all viewers"</span>
                        <ApprovalsChoice value=mode on_pick=pick_approvals/>
                    </span>
                }
            })
        })
        .into_any()
    });
    let phone = narrow_screen();
    let menu = ViewFn::from({
        let approvals_control = approvals_control.clone();
        move || {
            let approvals_control = approvals_control.clone();
            view! {
            <span class="session-header-menu">
                <Button
                    label="Menu"
                    variant=Variant::Ghost
                    size=Size::Toolbar
                    icon=IconName::More
                    icon_only=true
                    pressed=Signal::derive(move || Some(open.get() == Open::Menu))
                    on_press=move |()| open.update(|open| *open = if *open == Open::Menu { Open::Nothing } else { Open::Menu })
                />
                {move || menu_shown.get().then(|| view! {
                    <div class="session-header-popover" role="menu">
                        {(phone.get() && writable()).then(|| view! {
                            <Button label="Rename" variant=Variant::Text size=Size::Toolbar on_press=move |()| open.set(Open::Renaming(title.get_untracked()))/>
                            {approvals_control.run()}
                        })}
                        {(phone.get() && !shown.chat.get()).then(|| shown.mode.control())}
                        {writable().then(|| view! {
                            <ContinueButton refused=refused close_menu=move |()| open.set(Open::Nothing)/>
                        })}
                        <Button label="Delete" variant=Variant::Text size=Size::Toolbar on_press=move |()| {
                            confirm_refused.set(None);
                            open.set(Open::Deleting);
                        }/>
                    </div>
                })}
                {move || (open.get() == Open::Deleting).then(|| view! {
                    <Confirm
                        title=collection.delete_question(1)
                        text="This cannot be undone."
                        confirm="Delete"
                        id="session-delete"
                        refused=confirm_refused
                        on_confirm=delete
                        on_cancel=move |()| open.set(Open::Menu)
                    />
                })}
                {move || (open.get() == Open::Allowing).then(|| view! {
                    <Confirm
                        title="Allow without asking for this session?"
                        text="All viewers share this setting until the session unloads. Allow skips future approval prompts and approves everything waiting now:"
                        confirm="Allow"
                        id="session-allow"
                        items=waiting
                        refused=confirm_refused
                        on_confirm=move |()| {
                            let mode = ApprovalMode::Allow;
                            live.call(SetApprovals { mode }, confirm_refused, move |taken| {
                                if taken.is_some() {
                                    open.try_set(Open::Nothing);
                                }
                            });
                        }
                        on_cancel=move |()| open.set(Open::Nothing)
                    />
                })}
            </span>
        }
        .into_any()
        }
    });
    let refusal = move || {
        refused
            .get()
            .map(|refused| view! { <span class="session-header-refused">{refused}</span> })
    };
    let wide = ViewFn::from({
        let menu = menu.clone();
        move || {
            view! {
            <header class="session-header">
                <div class="session-header-head">
                    {move || badge.get().map(|badge| view! { <ProductBadge badge/> })}
                    {heading}
                    {move || (!shown.chat.get()).then(|| view! {
                        <span class="session-header-id">{detail.id.to_string().chars().take(8).collect::<String>()}</span>
                    })}
                </div>
                {needs}
                {move || stopped.get().map(|(glyph, words)| view! {
                    <span class="session-header-attention"><StateGlyph glyph=glyph text=words.to_owned() size=10/></span>
                })}
                {move || (!shown.chat.get()).then(chip)}
                {move || (!shown.chat.get() && viewers.get() > 0).then(|| {
                    let viewers = viewers.get();
                    let said = if viewers == 1 { "1 viewer".to_owned() } else { format!("{viewers} viewers") };
                    view! {
                        <span class="session-header-viewers"><Icon icon=IconName::Eye size=14 tone=Tone::Muted/><span>{said}</span></span>
                    }
                })}
                {approvals_control.run()}
                {shown.mode.control()}
                {menu.run()}
                {refusal}
            </header>
        }
        .into_any()
        }
    });
    // A phone's header: the way back, then the title and what the next message runs on and
    // in, which open the picker, then the menu.
    let draft = shown.live.draft;
    let (model, mode) = choosers(shown);
    let standing = Memo::new(move |_| {
        held.offered.with(|offered| {
            (held.away).with(|away| held.shown(|row| Line::of(row, offered, away).shown.standing))
        })
    });
    let using = Memo::new(move |_| {
        let chosen = model.value.get()?;
        model.choices.with(|choices| {
            Choice::of(choices, &chosen).map(|choice| {
                (
                    choice.delegation(),
                    choice.title.clone(),
                    choice.detail.clone(),
                )
            })
        })
    });
    let close = Callback::new(move |()| draft.picking.set(false));
    let picker = move || {
        (writable() && draft.picking.get()).then(|| {
            let modes = mode.get().map(|mode| mode.choices);
            view! {
                <PickerSheet
                    modes=modes
                    choices=model.choices
                    value=model.value
                    on_pick=model.on_pick
                    gone=model.gone
                    now=held.now
                    on_close=close
                />
            }
        })
    };
    let narrow_header = ViewFn::from(move || {
        let back = Signal::derive(move || collection.path.to_owned());
        let pick = move || {
            match renaming.get() || !writable() {
            true => heading().into_any(),
            false => view! {
                <button type="button" data-sk-hover="true" class="session-header-pick" on:click=move |_| draft.picking.set(true)>
                    <span class="session-header-pick-head">
                        {move || standing.get().map(|standing| view! { <StateGlyph glyph=row_glyph(standing) size=10/> })}
                        {move || badge.get().map(|badge| view! { <ProductBadge badge/> })}
                        <span class="session-header-pick-title">{title}</span>
                    </span>
                    <span class="session-header-pick-using">
                        {move || mode.get().map(|mode| mode.choices.value.get()).filter(|mode| !mode.is_empty()).map(|mode| view! {
                            <span class="session-header-pick-part">{format!("{mode} ·")}</span>
                        })}
                        {move || using.get().map(|(delegation, title, detail)| match delegation {
                            true => view! {
                                <Icon icon=IconName::Delegation size=11 tone=Tone::Second/>
                                <span class="session-header-pick-part session-header-pick-delegation">{format!("{title} ·")}</span>
                                <span class="session-header-pick-model">{detail}</span>
                            }
                            .into_any(),
                            false => view! { <span class="session-header-pick-model">{title}</span> }.into_any(),
                        })}
                        <Icon icon=IconName::ChevronDown size=9 tone=Tone::Muted/>
                    </span>
                </button>
            }
            .into_any(),
        }
        };
        view! {
            <header class="session-header-phone">
                <Button label="Back" variant=Variant::Ghost size=Size::Row icon=IconName::ChevronLeft icon_only=true href=Some(back)/>
                {pick}
                {needs}
                {menu.run()}
                {refusal}
            </header>
            {picker}
        }
        .into_any()
    });
    move || match phone.get() {
        true => narrow_header.run(),
        false => wide.run(),
    }
}
