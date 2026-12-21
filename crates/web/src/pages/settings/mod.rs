//! The settings screen: its heading and the strip of its sections over the section shown.
//! Its sections share one read of the configuration, and whose entries they show.

pub mod account;
mod accounts;
mod configuration;
mod delegations;
mod machines;
mod skills;

use leptos::prelude::*;
use leptos_router::components::Outlet;
use skyhook_display::config::effective::EffectiveEntry;

pub use configuration::{Defaults, McpServers, Modes, Providers};
pub use delegations::Delegations;
pub use machines::Machines;
pub use skills::Skills;

use super::shell::{self, Held, Signed};
use crate::{
    components::{PageHeader, SettingsScopeTabs, Tab, TabVariant, Tabs},
    editor::Configured,
    entries::{self, Kind, Section as Entries, Shows},
};

/// A section of the settings, and the paths under `settings/` it shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Machines,
    Configuration,
    Skills,
    Account,
}

impl Section {
    const ALL: [Self; 4] = [
        Self::Machines,
        Self::Configuration,
        Self::Skills,
        Self::Account,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Machines => "Machines",
            Self::Configuration => "Configuration",
            Self::Skills => "Skills",
            Self::Account => "Account",
        }
    }

    fn href(self) -> &'static str {
        match self {
            Self::Machines => "settings/machines",
            Self::Configuration => "settings/providers",
            Self::Skills => "settings/skills",
            Self::Account => "settings/account",
        }
    }

    /// The section a path under `settings/` is of.
    fn of(path: &str) -> Option<Self> {
        let first = path.split('/').next().unwrap_or_default();
        match first {
            "machines" => Some(Self::Machines),
            "skills" => Some(Self::Skills),
            "account" => Some(Self::Account),
            first => ConfigTab::of(first).map(|_| Self::Configuration),
        }
    }
}

const KINDS: [Entries; 4] = [
    Entries::Providers,
    Entries::Delegations,
    Entries::Mcp,
    Entries::Modes,
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigTab {
    Entries(Entries),
    Defaults,
}

impl ConfigTab {
    fn of(path: &str) -> Option<Self> {
        match path {
            "defaults" => Some(Self::Defaults),
            key => KINDS
                .into_iter()
                .find(|kind| kind.key() == key)
                .map(Self::Entries),
        }
    }
}

/// The settings screen around the section its address names.
#[component]
pub fn Settings() -> impl IntoView {
    let held = expect_context::<Held>();
    let signed = expect_context::<Signed>();
    let configured = Configured::new(held.link, signed.admin);
    provide_context(configured);
    let path = shell::at();
    // The path under `settings/`.
    let at = Memo::new(move |_| {
        path.with(|path| {
            let under = path.strip_prefix("settings").unwrap_or_default();
            under.trim_matches('/').to_owned()
        })
    });
    let section = Memo::new(move |_| at.with(|at| Section::of(at)));
    let sections = (Section::ALL.iter())
        .map(|section| Tab {
            href: Some(section.href().to_owned()),
            ..Tab::new(*section, section.label())
        })
        .collect::<Vec<_>>();
    let kinds = Signal::derive(move || {
        let shows = Shows {
            only: None,
            tab: configured.tab.get(),
        };
        configured.entries.with(|held| {
            let mut tabs = Vec::from(KINDS.map(|section| Tab {
                href: Some(format!("settings/{}", section.key())),
                count: Some(count(&Kind::of(section), &shows, held)),
                ..Tab::new(ConfigTab::Entries(section), section.label())
            }));
            if configured.admin.get() {
                tabs.push(Tab {
                    href: Some("settings/defaults".to_owned()),
                    ..Tab::new(ConfigTab::Defaults, "Defaults")
                });
            }
            tabs
        })
    });
    let kind = Signal::derive(move || at.with(|at| ConfigTab::of(at.split('/').next()?)));
    let link = || {
        Some((
            "settings/machines".to_owned(),
            "Per-machine settings".to_owned(),
        ))
    };
    let strip = move || match section.get() {
        Some(Section::Configuration) => Some(
            view! {
                <Show when=move || kind.get() != Some(ConfigTab::Defaults)>
                    <SettingsScopeTabs tab=configured.tab admin=configured.admin link=link()/>
                </Show>
                <div class="settings-kinds">
                    <Tabs variant=TabVariant::Sub inset=16 tabs=kinds active=kind/>
                </div>
            }
            .into_any(),
        ),
        Some(Section::Skills) => Some(
            view! { <SettingsScopeTabs tab=configured.tab admin=configured.admin/> }.into_any(),
        ),
        _ => None,
    };
    view! {
        <div class="settings-nav">
            <div class="settings-nav-head"><PageHeader title="Settings"/></div>
            <Tabs
                panel=false
                inset=16
                tabs=sections
                active=section
            />
        </div>
        {strip}
        <Outlet/>
    }
}

/// How many entries of `kind` a list shows as `shows` says.
fn count(kind: &Kind, shows: &Shows, held: &[EffectiveEntry]) -> u64 {
    entries::items(kind, shows, held).len() as u64
}
