//! Regular delegations are entries. A product's own delegation is a table of children
//! in its settings, listed once per owner with rows in that table. A new delegation is
//! either, as its kind is chosen.

use leptos::prelude::*;
use serde_json::{Map, Value};
use skyhook_base::decode::{Layer, Shape};
use skyhook_display::config::row::{Named, Row};
use skyhook_display::config::skill::TheirSkills;
use skyhook_display::identity::HostName;
use skyhook_display::product::{Badge, OwnDelegation};

use super::super::shell::Held;
use crate::{
    api,
    components::{
        ChoiceRow, Glyph, ListItem, OnEdit, OwnerChoice, Segment, SettingRows, SettingsListPane,
        SettingsPaneHeader,
    },
    editor::{Configured, Editor, ValueEditor},
    entries::{self, DelegationTable, Owner, Shows},
    live::{self, Configuring, Followed},
    page::Tasks,
    settings::{self, Control, Setting, State},
};

/// A product that makes a delegation of its own: its name, its badge, what it declares of
/// the delegation, and its settings as the account reads them.
#[derive(Clone)]
struct Own {
    host: HostName,
    badge: Option<Badge>,
    declared: OwnDelegation,
    followed: Followed<Configuring>,
    table: Memo<DelegationTable>,
}

#[component]
pub fn Delegations() -> impl IntoView {
    let held = expect_context::<Held>();
    let editor = super::configuration::editor(entries::Section::Delegations);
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
        let followed = live::follow(held.link, move || {
            Some(Configuring(named.clone(), TheirSkills::Hidden))
        });
        let section = declared.section.clone();
        let table = Memo::new(move |_| {
            let shows = Shows {
                only: None,
                tab: configured.tab.get(),
            };
            followed.held.with(|held| match held {
                Some(held) => shows.delegation(held, &section),
                None => DelegationTable::default(),
            })
        });
        Own {
            host: product,
            badge,
            declared,
            followed,
            table,
        }
    });
    let owns = Vec::from_iter(owns);
    let owns = StoredValue::new(owns);
    let own = RwSignal::new(None::<(HostName, Owner)>);
    let rows = Signal::derive(move || {
        let mut rows = Vec::new();
        for product in &*owns.read_value() {
            rows.extend(product.table.read().rows.keys().map(|owner| ListItem {
                badge: product.badge.clone(),
                owner: Some(owner.words()),
                ..ListItem::new(
                    (product.host.clone(), owner.clone()),
                    product.declared.name.as_str(),
                )
            }));
        }
        rows
    });
    let failure = Signal::derive(move || {
        owns.read_value().iter().find_map(|own| {
            own.followed
                .refused
                .with(|refused| refused.as_ref().map(ToString::to_string))
        })
    });
    let making = Making {
        editor,
        owns,
        shown: own,
    };
    let pane = move || {
        let (product, owner) = own.get_untracked()?;
        let product =
            owns.with_value(|owns| owns.iter().find(|own| own.host == product).cloned())?;
        Some(view! { <OwnPane own=product owner making/> })
    };
    let choice = ViewFn::from(move || {
        move || {
            let (_, layer) = editor.owners()?;
            Some(view! { <KindChoice making layer value=None/> })
        }
    });
    view! { <SettingsListPane editor choice=Some(choice) after=rows extra=own pane failure/> }
}

/// Where a new delegation is made: the list's editor, of a regular entry, and the product
/// delegation shown, of a product's own.
#[derive(Clone, Copy)]
struct Making {
    editor: Editor,
    owns: StoredValue<Vec<Own>>,
    shown: RwSignal<Option<(HostName, Owner)>>,
}

impl Making {
    /// What a new delegation of `layer`'s may be: a regular entry, which the list adds in
    /// every layer a product adds in, and each product's own that `layer` has none of yet:
    /// tracked.
    fn kinds(self, layer: Layer) -> Vec<Segment<Option<HostName>>> {
        let mut kinds = vec![Segment::new(None, "Delegation")];
        for own in &*self.owns.read_value() {
            if own.table.read().adds.contains(&layer) {
                let name = own.declared.name.as_str();
                kinds.push(Segment::new(Some(own.host.clone()), name));
            }
        }
        kinds
    }

    /// Show a new delegation of `kind`, of `layer`'s, in place of the new one shown.
    fn make(self, kind: Option<HostName>, layer: Layer) {
        match kind {
            Some(host) => {
                // Where no product's is shown, the editor's draft is the new one replaced.
                if self.shown.get_untracked().is_none() {
                    self.editor.revert();
                }
                self.shown.set(Some((host, Owner::in_layer(layer))));
            }
            None => {
                self.shown.set(None);
                self.editor.add();
                self.editor.reown(layer);
            }
        }
    }
}

/// What kind of delegation a new one of `layer`'s is, `value` the product whose own it is.
#[component]
fn KindChoice(making: Making, layer: Layer, value: Option<HostName>) -> impl IntoView {
    // The kind shown, chosen again, keeps its draft.
    let shown = value.clone();
    let on_change = Callback::new(move |kind| {
        if kind != shown {
            making.make(kind, layer);
        }
    });
    move || {
        let value = value.clone();
        view! { <ChoiceRow label="Kind" options=making.kinds(layer) value on_change/> }
    }
}

/// A product's delegation as `owner` writes its table: its name, the model it starts on and
/// its table, written where the account writes it and read elsewhere; and, of the
/// account's own, the deletion that leaves it to the system's. A save changes the rows
/// changed alone, each over its row as first changed.
#[component]
fn OwnPane(own: Own, owner: Owner, making: Making) -> impl IntoView {
    let configured = expect_context::<Configured>();
    let admin = configured.admin.get_untracked();
    let writes = owner.writes(admin);
    // The layer it writes, where the account writes it, else the account's own, by which
    // what it reads of another's is drawn.
    let layer = owner.layer().filter(|_| writes).unwrap_or(Layer::User);
    let section = own.declared.section.clone();
    let named = Named::Product(own.host.clone());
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
        let owner = owner.clone();
        move |_| {
            own.table
                .with(|table| table.rows.get(&owner).cloned().unwrap_or_default())
        }
    });
    let saved = Memo::new(move |_| held.with(|rows| !rows.is_empty()));
    // An empty draft was deliberately opened. Only a transition to empty means the
    // delegation was removed. Show the shared one again if the tab lists it.
    let product = own.host.clone();
    Effect::new(move |before| {
        let present = saved.get();
        if before == Some(true) && !present {
            let shared = own.table.read_untracked().rows.contains_key(&Owner::Shared);
            making
                .shown
                .set(shared.then(|| (product.clone(), Owner::Shared)));
        }
        present
    });
    // The table as it is shown: as the layer writes it with what was changed, or, read and
    // not written, as the account reads it.
    let document = {
        let section = section.clone();
        move |draft: &entries::ValuesDraft| {
            let table = match writes {
                true => draft.table(&section),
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
    let editor = ValueEditor::new(named, layer, held, |_| true, {
        let (section, name) = (section.clone(), name.clone());
        move |draft| {
            let shape = shape.read();
            let Some(Shape::Record(record)) = shape.as_ref() else {
                return Vec::new();
            };
            let table =
                settings::setting(record, section.as_str(), &document(draft), &offered.read());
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
                draft.show_names(&mut table);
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
                let mut notes = editor.draft.with(entries::ValuesDraft::name_errors);
                notes.extend(editor.notes());
                notes.extend(placed.map(|path| (path, NOT_CONFIGURED.to_owned())));
                notes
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
    let status = Signal::derive(move || {
        refused
            .get()
            .or_else(|| editor.refused())
            .map(|said| (Glyph::Failed, said))
    });
    // While it is new, what it is and whose: each choice shows another new one.
    let table = own.table;
    let host = own.host.clone();
    let choices = move || {
        if saved.get() {
            return None;
        }
        let adds = table.read().adds.clone();
        let host = host.clone();
        Some(view! {
            <KindChoice making layer value=Some(host.clone())/>
            <OwnerChoice choices=adds value=layer on_change=move |next| making.make(Some(host.clone()), next)/>
        })
    };
    let title = name.clone();
    let header = move || {
        let saved = saved.get();
        let tag = if saved {
            owner.words()
        } else {
            format!("New · {}", owner.words())
        };
        view! {
            <SettingsPaneHeader
                title=title.clone()
                status=status
                tag=tag
                dirty=editor.dirty()
                save_disabled=editor.blocked()
                deletable=saved && owner == Owner::You
                on_save=move |()| editor.save()
                on_revert=move |()| editor.revert()
                on_delete=move |()| editor.delete()
                refused=editor.removal
                deleting=editor.deleting
            />
        }
    };
    view! {
        <section data-pane=name.clone() class="settings-pane">
            {header}
            {editor.stale()}
            <div class="settings-pane-rows">
                {choices}
                <SettingRows key=name.clone() rows=editor.rows notes=notes read_only=!writes on_edit=on_edit/>
            </div>
        </section>
    }
}

/// What is said of a model named that is not configured.
const NOT_CONFIGURED: &str = "Not configured";
