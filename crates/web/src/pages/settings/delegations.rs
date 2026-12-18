//! The delegations: the shared configuration's, each an entry; and beside them, of each
//! owner the tab shows that writes any of it, or of the account's own and, to an admin, the
//! system's, each delegation a product makes of its own settings, drawn from the section of
//! them it declares its delegation table, on the model the product serves it starts on.

use leptos::prelude::*;
use serde_json::{Map, Value};
use skyhook_base::decode::{Layer, Shape};
use skyhook_display::config::effective::{Configuration, EffectiveEntry};
use skyhook_display::config::row::{Named, Row};
use skyhook_display::config::skill::TheirSkills;
use skyhook_display::identity::HostName;
use skyhook_display::product::{Badge, OwnDelegation};

use super::super::shell::Held;
use crate::{
    api,
    components::{
        Glyph, ListBeside, ListItem, OnEdit, Plus, SettingRows, SettingsList, SettingsPane,
        SettingsPaneHeader,
    },
    editor::{Configured, Editor, Readiness, ValueEditor},
    entries::{self, Owner, Shows},
    live::{self, Configuring, Followed},
    page::Tasks,
    settings::{self, Control, Setting, State},
};

/// A product that makes a delegation of its own: its name, its badge, what it declares of
/// the delegation, and its settings as the account reads them.
#[derive(Clone)]
struct Own {
    product: HostName,
    badge: Option<Badge>,
    declared: OwnDelegation,
    followed: Followed<Configuring>,
}

impl Own {
    fn holds(&self, entry: &EffectiveEntry) -> bool {
        matches!(&entry.row, Row::Entry { machine: None, section, .. } if *section == self.declared.section)
    }

    /// The entries of its delegation table of `owner`'s, as the account reads them, each of
    /// the system's an admin's own takes the place of among them: tracked.
    fn entries(&self, owner: &Owner) -> Vec<EffectiveEntry> {
        self.followed.held.with(|held| {
            held.iter()
                .flat_map(Configuration::shown)
                .filter(|entry| self.holds(entry) && Owner::of(&entry.layer) == *owner)
                .collect()
        })
    }

    /// Show each owner who has entries, as well as any layer the account can write.
    fn owners(&self, admin: bool) -> Vec<Owner> {
        self.followed.held.with(|held| {
            let Some(held) = held else {
                return Vec::new();
            };
            let mut owners = vec![Owner::You];
            let mut shared = admin;
            for entry in held.entries.iter().filter(|entry| self.holds(entry)) {
                let owner = Owner::of(&entry.layer);
                if owner == Owner::Shared {
                    shared = true;
                } else if !owners.contains(&owner) {
                    owners.push(owner);
                }
            }
            if shared {
                owners.insert(0, Owner::Shared);
            }
            owners
        })
    }
}

/// What the list picks: a delegation of the shared configuration, or a product's own of
/// its table's owner.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Picked {
    Entry(entries::Key),
    Own(HostName, Owner),
}

#[component]
pub fn Delegations() -> impl IntoView {
    let held = expect_context::<Held>();
    let editor = super::configuration::editor("delegations", "delegation", Readiness::Attention);
    // Each product that makes a delegation of its own, once, as the server offers them.
    let declared = Memo::new(move |_| {
        held.offered.with(|offered| {
            let mut declared: Vec<(HostName, Option<Badge>, OwnDelegation)> = Vec::new();
            for offered in offered {
                let profile = &offered.profile;
                let Some(delegation) = profile.delegation.clone() else {
                    continue;
                };
                if !declared
                    .iter()
                    .any(|(product, ..)| *product == profile.host)
                {
                    declared.push((profile.host.clone(), profile.badge.clone(), delegation));
                }
            }
            declared
        })
    });
    move || view! { <Listed editor declared=declared.get()/> }
}

/// The delegations beside each of `declared`'s own, each followed while the list stands.
#[component]
fn Listed(
    editor: Editor,
    declared: Vec<(HostName, Option<Badge>, OwnDelegation)>,
) -> impl IntoView {
    let configured = expect_context::<Configured>();
    let held = expect_context::<Held>();
    let owns = declared.into_iter().map(|(product, badge, declared)| {
        let named = Named::Product(product.clone());
        Own {
            product,
            badge,
            declared,
            followed: live::follow(held.link, move || {
                Some(Configuring(named.clone(), TheirSkills::Hidden))
            }),
        }
    });
    let owns = Vec::from_iter(owns);
    let owns = StoredValue::new(owns);
    let own = RwSignal::new(None::<(HostName, Owner)>);
    Effect::new(move |_| {
        configured.tab.track();
        own.set(None);
    });
    let picked = Memo::new(move |_| match own.get() {
        Some((product, owner)) => Some(Picked::Own(product, owner)),
        None => editor.picked().map(Picked::Entry),
    });
    let rows = Signal::derive(move || {
        let shows = Shows {
            only: None,
            tab: configured.tab.get(),
        };
        let admin = configured.admin.get();
        let mut rows = Vec::from_iter(
            editor
                .rows()
                .into_iter()
                .map(|row| row.keyed(Picked::Entry)),
        );
        // Of each owner it shows, each product's that it writes any of, or whose first row
        // the account may add.
        owns.with_value(|owns| {
            for own in owns {
                let listed = own
                    .owners(admin)
                    .into_iter()
                    .filter(|owner| shows.holds(owner));
                rows.extend(listed.map(|owner| ListItem {
                    badge: own.badge.clone(),
                    owner: Some(owner.words()),
                    ..ListItem::new(
                        Picked::Own(own.product.clone(), owner),
                        own.declared.name.as_str(),
                    )
                }));
            }
        });
        rows
    });
    let plus = Signal::derive(move || {
        editor.plus().map(|label| Plus {
            label,
            on_add: Callback::new(move |()| {
                own.set(None);
                editor.add();
            }),
        })
    });
    let pick = move |key: Picked| match key {
        Picked::Own(product, owner) => own.set(Some((product, owner))),
        Picked::Entry(key) => {
            own.set(None);
            editor.pick(key);
        }
    };
    let begun = Memo::new(move |_| editor.begun());
    let list = move || {
        view! { <SettingsList placeholder=editor.placeholder() rows=rows plus=plus selected=picked on_pick=pick/> }
    };
    view! {
        <ListBeside list=list>
            {move || {
                begun.get();
                match picked.get() {
                    Some(Picked::Own(product, owner)) => {
                        let found = owns.with_value(|owns| owns.iter().find(|own| own.product == product).cloned());
                        found.map(|own| view! { <OwnPane own owner/> }.into_any())
                    }
                    Some(Picked::Entry(_)) => Some(view! { <SettingsPane editor/> }.into_any()),
                    None => None,
                }
            }}
        </ListBeside>
    }
}

/// A product's delegation as `owner` writes its table: its name, the model it starts on and
/// its table, written where the account writes it and read elsewhere; and, of the
/// account's own, the deletion that leaves it to the system's. A save changes the rows
/// changed alone, each over its row as first changed.
#[component]
fn OwnPane(own: Own, owner: Owner) -> impl IntoView {
    let configured = expect_context::<Configured>();
    let admin = configured.admin.get_untracked();
    let writes = owner.writes(admin);
    // The layer it writes, where the account writes it, else the account's own, by which
    // what it reads of another's is drawn.
    let layer = owner.layer().filter(|_| writes).unwrap_or(Layer::User);
    let section = own.declared.section.clone();
    let named = Named::Product(own.product.clone());
    // What the layer may write of the product's settings: the layer's own, else the
    // account's, by which what an account reads of the system's is drawn.
    let shape = RwSignal::new(None::<Shape>);
    let refused = RwSignal::new(None::<String>);
    let tasks = Tasks::here();
    {
        let named = named.clone();
        tasks.spawn(async move {
            match api::schema(&named, layer).await {
                Ok(read) => drop(shape.try_set(Some(read))),
                Err(failure) => drop(refused.try_set(Some(failure.said()))),
            }
        });
    }
    let held = Memo::new({
        let (own, owner) = (own.clone(), owner.clone());
        move |_| own.entries(&owner)
    });
    let editor = ValueEditor::new(named, Signal::stored(layer), held, |_| true);
    // The table as it is shown: as the layer writes it with what was changed, or, read and
    // not written, as the account reads it.
    let document = {
        let section = section.clone();
        move || {
            let table = match writes {
                true => editor.draft.with(|draft| draft.table(&section)),
                false => held.with(|held| {
                    let shown = held.iter().filter_map(|entry| {
                        let Row::Entry { name, .. } = &entry.row else {
                            return None;
                        };
                        Some((name.as_str().to_owned(), entries::shown(&entry.shown)?))
                    });
                    shown.collect::<Map<_, _>>()
                }),
            };
            Value::Object(Map::from_iter([(
                section.as_str().to_owned(),
                Value::Object(table),
            )]))
        }
    };
    let offered = Memo::new(move |_| configured.entries.with(|held| entries::offered(held, None)));
    let started = Memo::new({
        let own = own.clone();
        move |_| {
            own.followed
                .held
                .with(|held| held.as_ref().and_then(|held| held.delegation.clone()))
        }
    });
    let name = own.declared.name.as_str().to_owned();
    let rows = Memo::new({
        let (section, name) = (section.clone(), name.clone());
        move |_| {
            let shape = shape.read();
            let Some(Shape::Record(record)) = shape.as_ref() else {
                return Vec::new();
            };
            let table = settings::setting(record, section.as_str(), &document(), &offered.read());
            let fixed = |key: &str, label: &str, text: String| Setting {
                path: vec![key.to_owned()],
                label: label.to_owned(),
                state: State::Set,
                nullable: false,
                required: false,
                control: Control::fixed(text),
            };
            let model = started.with(|started| {
                let model = started.as_ref().and_then(|started| started.model.as_ref());
                model.map_or_else(|| "None".to_owned(), ToString::to_string)
            });
            let mut rows = vec![
                fixed("name", "Name", name.clone()),
                fixed("model", "Model", model),
            ];
            // The table reads as a delegation's children, each added as a child.
            rows.extend(table.map(|mut table| {
                if let Control::Table { called, .. } = &mut table.control {
                    *called = Some("child".to_owned());
                }
                Setting {
                    label: "Children".to_owned(),
                    ..table
                }
            }));
            rows
        }
    });
    // What the product says it leaves out of the delegation, where it is named.
    let notes = Signal::derive({
        let section = section.clone();
        move || {
            started.with(|started| {
                let left_out = started.iter().flat_map(|started| &started.left_out);
                let placed = left_out.map(|left_out| left_out.path(section.as_str()));
                placed
                    .map(|path| (path, NOT_CONFIGURED.to_owned()))
                    .collect::<Vec<_>>()
            })
        }
    });
    let on_edit: OnEdit = Callback::new(move |(path, edit): (settings::Path, settings::Edit)| {
        shape.with_untracked(|shape| {
            let Some(shape) = shape else {
                return Ok(());
            };
            editor
                .draft
                .try_update(|draft| draft.edit(shape, &path, edit))
                .unwrap_or(Ok(()))
        })
    });
    let delete = move |()| {
        editor.draft.update(entries::ValuesDraft::clear);
        editor.save();
    };
    let status = Signal::derive(move || {
        refused
            .get()
            .or_else(|| editor.refused())
            .map(|said| (Glyph::Failed, said))
    });
    view! {
        <section data-pane=name.clone() class="settings-pane">
            <SettingsPaneHeader
                title=name.clone()
                status=status
                tag=(!writes).then(|| owner.words())
                dirty=editor.dirty()
                deletable=writes && owner == Owner::You
                on_save=move |()| editor.save()
                on_revert=move |()| editor.revert()
                on_delete=delete
            />
            {editor.stale()}
            <div class="settings-pane-rows">
                <SettingRows key=name.clone() rows=rows notes=notes read_only=!writes on_edit=on_edit/>
            </div>
        </section>
    }
}

/// What is said of a model named that is not configured.
const NOT_CONFIGURED: &str = "Not configured";
