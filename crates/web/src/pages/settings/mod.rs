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
    components::{PageHeader, Scoped, SettingsScopeTabs, Tab, TabVariant, Tabs},
    editor::Configured,
    entries::{self, Kind, Shows},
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

    fn key(self) -> &'static str {
        match self {
            Self::Machines => "machines",
            Self::Configuration => "configuration",
            Self::Skills => "skills",
            Self::Account => "account",
        }
    }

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
            first => (KINDS.iter())
                .any(|(at, ..)| *at == first)
                .then_some(Self::Configuration),
        }
    }
}

/// The kinds of the configuration's entries, by path, name and section; the defaults are
/// values, not entries, and are counted as none.
const KINDS: [(&str, &str, Option<&str>); 5] = [
    ("providers", "Providers", Some("providers")),
    ("delegations", "Delegations", Some("delegations")),
    ("mcp", "MCP servers", Some("mcp")),
    ("modes", "Modes", Some("modes")),
    ("defaults", "Defaults", None),
];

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
            ..Tab::new(section.key(), section.label())
        })
        .collect::<Vec<_>>();
    let kinds = Signal::derive(move || {
        let shows = Shows {
            only: None,
            tab: configured.tab.get(),
        };
        configured.entries.with(|held| {
            (KINDS.iter())
                .map(|(at, label, section)| Tab {
                    href: Some(format!("settings/{at}")),
                    count: section.map(|section| count(&Kind::of(section), &shows, held)),
                    ..Tab::new(*at, *label)
                })
                .collect::<Vec<_>>()
        })
    });
    let kind =
        Signal::derive(move || at.with(|at| at.split('/').next().unwrap_or_default().to_owned()));
    let tabbed = Scoped::Tab(configured.tab);
    // A screen of values is written as the account's own or, by an admin, the system's.
    let scoped = Signal::derive(move || match kind.get() == "defaults" {
        true => Scoped::Values(configured.values),
        false => tabbed,
    });
    let link = || {
        Some((
            "settings/machines".to_owned(),
            "Per-machine settings".to_owned(),
        ))
    };
    let configuration_tabs = move || {
        view! { <SettingsScopeTabs scoped=scoped.get() admin=configured.admin link=link()/> }
    };
    let strip = move || match section.get() {
        Some(Section::Configuration) => Some(
            view! {
                {configuration_tabs}
                <div class="settings-kinds">
                    <Tabs variant=TabVariant::Sub inset=16 tabs=kinds active=kind/>
                </div>
            }
            .into_any(),
        ),
        Some(Section::Skills | Section::Machines) => {
            Some(view! { <SettingsScopeTabs scoped=tabbed admin=configured.admin/> }.into_any())
        }
        _ => None,
    };
    view! {
        <div class="settings-nav">
            <div class="settings-nav-head"><PageHeader title="Settings"/></div>
            <Tabs
                panel=false
                inset=16
                tabs=sections
                active=Signal::derive(move || section.get().map(Section::key).unwrap_or_default().to_owned())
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
