//! The skills of the layers the account reads, as a tree of their directories and files
//! beside their open tabs: each skill's directory marked usable or with why discovery skipped
//! it, which its pane offers to resolve; a text file in the editor, saved over the revision
//! it was read at; any other file by its size, to download.

use std::collections::BTreeSet;

use leptos::prelude::*;
use skyhook_base::decode::Layer;
use skyhook_display::code::Language;
use skyhook_display::config::Revision;
use skyhook_display::config::skill::{
    INSTRUCTIONS_FILE, SkillDirectory, SkillFile, SkillState, TheirSkills,
};

use crate::opens::{Read, Reading, Refused, Sent};
use crate::{
    api,
    components::{
        Button, CodeEditor, Drawn, FileView, Glyph, IconName, Input, Kept, ListBeside, ListLayout,
        Mark, Notice, NoticeTone, Opt, OwnerChoice, Select, SettingsPaneHeader, Size, Tab, Tabs,
        Tone, TreeEditState, TreeEdits, TreeRow, Variant, narrow,
    },
    editor::Configured,
    entries::{Owner, Shows},
    page::Tasks,
    skills::{self, Fix, Is, Line, Node, Opens},
};

type Naming = crate::components::Naming<Node, Layer>;

#[component]
pub fn Skills() -> impl IntoView {
    let configured = expect_context::<Configured>();
    // Every other account's skills are read, of an admin, only while this page shows them.
    Effect::new(move |_| {
        let theirs = match configured.admin.get() {
            true => TheirSkills::Shown,
            false => TheirSkills::Hidden,
        };
        configured.theirs.set(theirs);
    });
    on_cleanup(move || {
        configured.theirs.try_set(TheirSkills::Hidden);
    });
    let tasks = Tasks::here();
    let skills = Memo::new(move |_| {
        configured.followed.held.with(|held| {
            held.as_ref()
                .map(|held| held.skills.clone())
                .unwrap_or_default()
        })
    });
    let open_rows = RwSignal::new(BTreeSet::<Node>::new());
    let drawer = RwSignal::new(false);
    let skipped = RwSignal::new(None::<Node>);
    let state = TreeEditState::<Node, Layer>::new();
    let TreeEditState {
        naming,
        misnamed,
        deleting,
        removal,
    } = state;
    let query = RwSignal::new(String::new());
    let opens = RwSignal::new_local(Opens::default());
    // A skipped directory can take the place of the active editor without closing it.
    let selected = Memo::new(move |_| {
        skipped
            .get()
            .or_else(|| opens.with(|opens| opens.shown().map(|open| open.key.clone())))
    });
    let refused = RwSignal::new(None::<String>);
    // Folders and files named here that no save has made yet.
    let pending = RwSignal::new(Vec::<Node>::new());
    // Folders named here that no file is saved in yet.
    let folders = RwSignal::new(Vec::<Node>::new());
    crate::page::protect(move || {
        opens.with(Opens::unfinished)
            || naming.with(Option::is_some)
            || pending.with(|made| !made.is_empty())
            || folders.with(|made| !made.is_empty())
    });
    let scope = move || Shows {
        only: None,
        tab: configured.tab.get(),
    };
    Effect::new(move |_| {
        let shows = scope();
        // Changing the layer filter closes hidden tabs but keeps drafts, including new files.
        opens.update(|opens| {
            for node in opens.tabs() {
                if !shows.holds(&node.owner) {
                    opens.close(&node);
                }
            }
        });
        skipped.set(None);
        naming.set(None);
        deleting.set(None);
    });
    // What a save made is no longer pending once the skills hold it.
    Effect::new(move |_| {
        skills.with(|skills| {
            let made = |node: &Node| skills::held(skills, node);
            if pending.with_untracked(|pending| pending.iter().any(made)) {
                pending.update(|pending| pending.retain(|node| !made(node)));
            }
            if folders.with_untracked(|folders| folders.iter().any(made)) {
                folders.update(|folders| folders.retain(|node| !made(node)));
            }
        });
    });
    let writes = move |owner: &Owner| owner.writes(configured.admin.get());
    // The skills held, with the folders and files named here and not yet saved.
    let shown = Memo::new(move |_| {
        let mut shown = skills.get();
        pending.with(|pending| {
            for node in pending {
                let at = shown.iter().position(|skill| {
                    Owner::of_skill(skill) == node.owner && skill.name == node.skill
                });
                let at = at.unwrap_or_else(|| {
                    let usable = SkillState::Usable {
                        description: String::new(),
                    };
                    // Only a layer the account writes is named a new skill in.
                    let layer = node.owner.layer().unwrap_or(Layer::User);
                    shown.push(SkillDirectory::new(
                        layer,
                        node.skill.clone(),
                        usable,
                        Vec::new(),
                    ));
                    shown.len() - 1
                });
                if !node.path.is_empty()
                    && !shown[at].files.iter().any(|file| file.path == node.path)
                {
                    shown[at].hold(SkillFile {
                        path: node.path.clone(),
                        bytes: 0,
                        revision: Revision::new(String::new()),
                    });
                }
            }
        });
        let shows = scope();
        shown.retain(|skill| {
            let owner = Owner::of_skill(skill);
            shows.holds(&owner) && (writes(&owner) || skill.state.usable())
        });
        shown.sort_by_cached_key(|skill| (Owner::of_skill(skill), skill.name.clone()));
        shown
    });
    let open_file = move |node: Node| {
        skipped.set(None);
        drawer.set(false);
        let fresh = pending.with_untracked(|pending| pending.contains(&node));
        let reading = opens.try_update(|opens| opens.skill_tab(node.clone(), fresh));
        if let Some(Some(reading)) = reading {
            tasks.spawn(read_file(opens, node, reading));
        }
    };
    let open_skill = Callback::new(move |node: Node| {
        open_rows.update(|open| {
            open.insert(node.clone());
        });
        let marked = skills.with_untracked(|skills| {
            skills::directory(skills, &node).is_some_and(|skill| skill.state.mark().is_some())
        });
        if marked {
            skipped.set(Some(node));
            drawer.set(false);
        } else {
            open_file(node.within(INSTRUCTIONS_FILE));
        }
    });
    let directories = Memo::new(move |_| {
        shown.with(|shown| {
            shown
                .iter()
                .map(|skill| Node::skill(Owner::of_skill(skill), &skill.name))
                .collect::<Vec<_>>()
        })
    });
    // Open the first usable skill once the list arrives, not again after closing the last tab.
    Effect::new(move |opened| {
        let tab = configured.tab.get();
        if opened == Some(Some(tab)) || selected.with_untracked(Option::is_some) {
            return Some(tab);
        }
        let first = shown.with(|shown| {
            shown
                .iter()
                .find(|skill| skill.state.usable())
                .map(|skill| Node::skill(Owner::of_skill(skill), &skill.name))
        });
        first.map(|node| {
            open_rows.update(|rows| {
                rows.insert(node.clone());
            });
            open_file(node.within(INSTRUCTIONS_FILE));
            tab
        })
    });
    // The files open follow their revisions as the skills read them.
    Effect::new(move |_| {
        let again = skills.with(|skills| {
            opens
                .try_update_untracked(|opens| skills::follow(opens, skills))
                .unwrap_or_default()
        });
        for (node, reading) in again {
            tasks.spawn(read_file(opens, node, reading));
        }
    });
    let rename = move |node: Node, to: Node| {
        naming.set(None);
        refused.set(None);
        let Some(layer) = node.owner.layer() else {
            return;
        };
        let stored = skills.with_untracked(|skills| skills::held(skills, &node));
        let read = skills.with_untracked(|skills| skills::revision(skills, &node));
        tasks.spawn(async move {
            if stored {
                let named = if node.path.is_empty() {
                    &to.skill
                } else {
                    &to.path
                };
                if let Err(failure) =
                    api::rename_skill(layer, &node.skill, &node.path, named, read.as_ref()).await
                {
                    return refused.set(Some(failure.said()));
                }
            }
            // Renaming a directory moves its open tabs and any not-yet-saved children too.
            let moved = |held: &Node| held.moved(&node, &to);
            opens.update(|opens| opens.rename(moved));
            open_rows.update(|rows| *rows = rows.iter().map(moved).collect());
            for rows in [pending, folders] {
                rows.update(|rows| *rows = rows.iter().map(moved).collect());
            }
            skipped.update(|picked| *picked = picked.as_ref().map(moved));
        });
    };
    let named = move |given: Naming, typed: String| {
        let made = match &given {
            Naming::Row(node) => node.renamed(&typed),
            Naming::Root(layer) => Node::new_skill(Owner::in_layer(*layer), &typed),
            Naming::Folder(parent) | Naming::File(parent) => parent.new_within(&typed),
        };
        let made = match made {
            Ok(made) => made,
            Err(misnamed_as) => return misnamed.set(Some(misnamed_as.to_string())),
        };
        // Do not give a new buffer the same key as an existing file or draft.
        if let Naming::Row(node) = &given
            && *node == made
        {
            return naming.set(None);
        }
        if skills.with_untracked(|skills| skills::held(skills, &made))
            || [pending, folders]
                .into_iter()
                .any(|rows| rows.with_untracked(|rows| rows.iter().any(|row| made.holds(row))))
            || opens.with_untracked(|opens| opens.files().iter().any(|file| made.holds(&file.key)))
        {
            return misnamed.set(Some(format!("{} already exists.", made.name())));
        }
        match given {
            Naming::Row(node) => return rename(node, made),
            Naming::Root(_) => {
                let file = made.within(INSTRUCTIONS_FILE);
                if !untrack(scope).holds(&made.owner) {
                    configured.tab.set(crate::entries::Tab::All);
                }
                pending.update(|pending| pending.push(file.clone()));
                open_rows.update(|open| {
                    open.insert(made);
                });
                open_file(file);
            }
            Naming::Folder(_) => {
                open_rows.update(|open| {
                    open.extend(made.holders());
                    open.insert(made.clone());
                });
                folders.update(|folders| folders.push(made.clone()));
                return naming.set(Some(Naming::File(made)));
            }
            Naming::File(_) => {
                open_rows.update(|open| open.extend(made.holders()));
                pending.update(|pending| pending.push(made.clone()));
                open_file(made);
            }
        }
        naming.set(None);
    };
    // A row asked of is asked no more once it goes, here or elsewhere.
    Effect::new(move |_| {
        let gone = deleting.with(|asked| {
            asked.as_ref().is_some_and(|asked| {
                let held = skills.with(|skills| skills::held(skills, asked));
                let named = |nodes: &Vec<Node>| nodes.iter().any(|node| asked.holds(node));
                !held && !pending.with(named) && !folders.with(named)
            })
        });
        if gone {
            deleting.set(None);
            removal.set(None);
        }
    });
    let remove = move |node: Node| {
        removal.set(None);
        let Some(layer) = node.owner.layer() else {
            return;
        };
        let stored = skills.with_untracked(|skills| skills::held(skills, &node));
        tasks.spawn(async move {
            if stored && let Err(failure) = api::delete_skill(layer, &node.skill, &node.path).await
            {
                return removal.set(Some(failure.said()));
            }
            opens.update(|opens| opens.deleted(&node));
            if skipped.with_untracked(|selected| selected.as_ref() == Some(&node)) {
                skipped.set(None);
            }
            pending.update(|pending| pending.retain(|held| !node.holds(held)));
            folders.update(|folders| folders.retain(|held| !node.holds(held)));
        });
    };
    let parts = RowParts {
        selected,
        edits: TreeEdits {
            state,
            named: Callback::new(move |(given, typed)| named(given, typed)),
            remove: Callback::new(remove),
        },
        skills,
        open_rows,
        open_file: Callback::new(open_file),
        open_skill,
        pending,
        opens,
    };
    // The rows of each owner's skills the tab shows as one tree, the system's first, each
    // skill saying whose it is and each row with its actions where the account writes it;
    // skipped directories only to whoever writes them. Each row is drawn once for what it
    // names, and follows what it shows.
    let kept = Memo::new(move |_| opens.with(Opens::kept));
    let layer_rows = move |owner: Owner| {
        let editable = writes(&owner);
        let lines = Memo::new(move |_| {
            let query = query.get();
            shown.with(|shown| {
                skills.with(|held| {
                    let replacing = |skill: &SkillDirectory| {
                        Owner::of_skill(skill) == Owner::You && skill.replaces(held)
                    };
                    let (folders, kept) = (folders.get(), kept.get());
                    let drafts = (&folders[..], &kept[..]);
                    open_rows
                        .with(|open| skills::lines(shown, drafts, &owner, open, &query, &replacing))
                })
            })
        });
        let nodes = move || {
            lines.with(|lines| {
                lines
                    .iter()
                    .map(|line| line.node.clone())
                    .collect::<Vec<_>>()
            })
        };
        let line_of = move |node: Node| {
            Memo::new(move |_| {
                lines.with(|lines| lines.iter().find(|line| line.node == node).cloned())
            })
        };
        view! {
            <For each=nodes key=Clone::clone let:node>
                {row(node.clone(), line_of(node), editable, parts)}
            </For>
        }
    };
    let owners = Memo::new(move |_| {
        let mut owners = directories.with(|nodes| {
            nodes
                .iter()
                .map(|node| node.owner.clone())
                .collect::<BTreeSet<_>>()
        });
        // A deleted directory can still hold a draft, even when its layer now has no skills.
        let shows = scope();
        owners.extend(
            kept.get()
                .into_iter()
                .map(|node| node.owner)
                .filter(|owner| shows.holds(owner)),
        );
        owners
    });
    let tree = move || owners.get().into_iter().map(layer_rows).collect_view();
    // A new skill is named under the plus: the account's own, or, as an admin chooses, the
    // system's.
    let adding_skill = Memo::new(move |_| matches!(naming.get(), Some(Naming::Root(_))));
    let adding = move || {
        if !adding_skill.get() {
            return None;
        }
        let layer = Signal::derive(move || match naming.get() {
            Some(Naming::Root(layer)) => layer,
            _ => Layer::User,
        });
        let choices = vec![Layer::User, Layer::System];
        let owned = move |next| naming.set(Some(Naming::Root(next)));
        let owners = (configured.admin.get_untracked())
            .then(|| view! { <OwnerChoice choices=choices value=layer on_change=owned/> });
        Some(view! { {owners} {parts.edits.field(0, true)} })
    };
    let folder = Memo::new(move |_| selected.get().map(|node| node.within("")));
    let pick = move |node| {
        query.set(String::new());
        open_skill.run(node);
    };
    let options = Signal::derive(move || {
        directories
            .get()
            .into_iter()
            .map(|node| {
                let label = format!("{} · {}", node.skill, node.owner.words());
                Opt::new(node, label)
            })
            .collect::<Vec<_>>()
    });
    let description = move || {
        let node = folder.get()?;
        shown.with(|shown| match &skills::directory(shown, &node)?.state {
            SkillState::Usable { description } | SkillState::Unlisted { description, .. } => {
                Some(description.clone())
            }
            SkillState::Skipped(skip) => Some(skills::reason(skip).to_owned()),
        })
    };
    let add_skill = move |()| {
        drawer.set(true);
        query.set(String::new());
        naming.set(Some(Naming::Root(Layer::User)));
    };
    let narrow = narrow();
    let new_file = move || {
        let node = folder.get().filter(|node| writes(&node.owner))?;
        let add = move |()| {
            drawer.set(true);
            query.set(String::new());
            open_rows.update(|rows| {
                rows.insert(node.clone());
            });
            naming.set(Some(Naming::File(node.clone())));
        };
        Some(
            view! { <Button label="New file" icon=IconName::FilePlus icon_only=narrow.get() size=Size::Row variant=Variant::Text on_press=add/> },
        )
    };
    let dirty = Memo::new(move |_| {
        opens.with(|opens| {
            opens
                .files()
                .iter()
                .filter(|open| open.dirty())
                .map(|open| open.key.clone())
                .collect::<BTreeSet<_>>()
        })
    });
    let summary = move || {
        let count = shown.with(|shown| shown.iter().map(|skill| skill.files.len()).sum::<usize>());
        let files = if count == 1 {
            "1 file".to_owned()
        } else {
            format!("{count} files")
        };
        let shows = scope();
        let unsaved =
            dirty.with(|dirty| dirty.iter().filter(|node| shows.holds(&node.owner)).count());
        if unsaved == 0 {
            files
        } else {
            format!("{files} · {unsaved} unsaved")
        }
    };
    let list = move || {
        view! {
            <div class="settings-skills-tree">
                <div class="settings-skills-find">
                    <Input value=query kind="search" placeholder="Find a file" size=Size::Toolbar on_input=move |typed| query.set(typed)/>
                    <span class="settings-skills-toggle">
                        <Button label="Close files" icon_only=true icon=IconName::Close size=Size::Row variant=Variant::Ghost on_press=move |()| drawer.set(false)/>
                    </span>
                </div>
                <nav class="settings-skills-groups" aria-label="File explorer">
                    {adding}
                    {tree}
                </nav>
                <div class="settings-skills-summary">{summary}</div>
            </div>
        }
    };
    // If a skipped directory is fixed or disappears, show the active tab again.
    Effect::new(move |_| {
        if let Some(node) = skipped.get()
            && shown.with(|shown| {
                skills::directory(shown, &node).is_none_or(|skill| skill.state.mark().is_none())
            })
        {
            skipped.set(None);
        }
    });
    let pane = move || {
        let node = skipped.get()?;
        let skip = skills.with(|skills| skills::directory(skills, &node)?.state.mark())?;
        let editable = writes(&node.owner);
        let fixes = match (editable, skills::fix(&skip)) {
            (false, _) | (_, Fix::Delete) => None,
            (true, Fix::CreateInstructions) => {
                let file = node.within(INSTRUCTIONS_FILE);
                Some((
                    "Create SKILL.md",
                    Callback::new(move |()| {
                        pending.update(|pending| pending.push(file.clone()));
                        open_file(file.clone());
                    }),
                ))
            }
            (true, Fix::Rename) => {
                let node = node.clone();
                Some((
                    "Rename",
                    Callback::new(move |()| {
                        drawer.set(true);
                        naming.set(Some(Naming::Row(node.clone())));
                    }),
                ))
            }
            (true, Fix::OpenInstructions) => {
                let file = node.within(INSTRUCTIONS_FILE);
                Some((
                    "Open SKILL.md",
                    Callback::new(move |()| open_file(file.clone())),
                ))
            }
        };
        let reason = skills::reason(&skip);
        let gone = node.clone();
        Some(view! {
            <section data-pane=node.skill.clone() data-skill-view="skipped" class="settings-skills-pane">
                <SettingsPaneHeader
                    title=node.skill.clone()
                    status=Signal::stored(Some((Glyph::Failed, reason.to_owned())))
                    dirty=Signal::stored(false)
                    deletable=editable
                    on_delete=move |()| remove(gone.clone())
                    refused=removal
                />
                <div class="settings-skills-body">
                    {fixes.map(|(label, press)| view! {
                        <div role="group">
                            <Button label=label variant=Variant::Secondary size=Size::Toolbar on_press=press/>
                        </div>
                    })}
                </div>
            </section>
        })
    };
    let held = Memo::new(move |_| opens.with(Opens::tabs));
    let tabs = Signal::derive(move || {
        let nodes = held.get();
        nodes
            .iter()
            .map(|node| {
                let same_name = nodes
                    .iter()
                    .any(|other| other != node && other.name() == node.name());
                let label = if same_name {
                    format!("{} · {}/{}", node.owner.words(), node.skill, node.path)
                } else {
                    node.name().to_owned()
                };
                let close = node.clone();
                Tab {
                    mark: dirty
                        .with(|dirty| dirty.contains(node))
                        .then_some(Mark::Modified),
                    on_close: Some(Callback::new(move |()| {
                        opens.update(|opens| opens.close(&close))
                    })),
                    ..Tab::new(node.clone(), label)
                }
            })
            .collect::<Vec<_>>()
    });
    let layout = ListLayout::Drawer {
        width: 280,
        open: drawer,
        dismiss: "Dismiss file explorer",
    };
    let toggle = move |()| drawer.update(bool::toggle);
    view! {
        <div class="settings-skills">
            <div class="settings-skills-head">
                <label>"Skill"
                    <Select label="Skill" options value=folder placeholder="Choose a skill…" size=Size::Toolbar on_change=pick/>
                </label>
                <span class="settings-skills-description">{description}</span>
                {move || folder.get().is_some_and(|node| !writes(&node.owner)).then_some("Read only")}
                <Button label="Add a skill" icon=IconName::Plus variant=Variant::Text size=Size::Row on_press=add_skill/>
            </div>
            <ListBeside list layout>
                <div class="settings-skills-editor">
                    <div class="settings-skills-tabs">
                        <span class="settings-skills-toggle">
                            <Button label="Files" icon=IconName::LayoutSplit size=Size::Row variant=Variant::Ghost on_press=toggle/>
                        </span>
                        <Tabs tabs=tabs inset=0 active=selected on_pick=open_file/>
                        {new_file}
                    </div>
                    {move || refused.get().or_else(|| configured.said()).map(|said| view! { <Notice tone=NoticeTone::Bad lines=vec![said]/> })}
                    {pane}
                    {move || selected.with(Option::is_none).then(|| view! {
                        <div class="settings-skills-empty">"Open a file or add a skill."</div>
                    })}
                    <For each=move || held.get() key=Clone::clone let(node)>
                        <Kept class="settings-skills-file" shown=Signal::derive({
                            let node = node.clone();
                            move || selected.with(|picked| picked.as_ref() == Some(&node))
                        })>
                            <FilePane open=opens node=node refused tasks/>
                        </Kept>
                    </For>
                </div>
            </ListBeside>
        </div>
    }
}

/// What a tree's rows share.
#[derive(Clone, Copy)]
struct RowParts {
    selected: Memo<Option<Node>>,
    edits: TreeEdits<Node, Layer>,
    skills: Memo<Vec<SkillDirectory>>,
    open_rows: RwSignal<BTreeSet<Node>>,
    open_file: Callback<Node>,
    open_skill: Callback<Node>,
    pending: RwSignal<Vec<Node>>,
    opens: RwSignal<Opens, LocalStorage>,
}

fn row(node: Node, line: Memo<Option<Line>>, editable: bool, parts: RowParts) -> impl IntoView {
    let RowParts {
        selected,
        edits,
        skills,
        open_rows,
        open_file,
        open_skill,
        pending,
        opens,
    } = parts;
    let name = node.name().to_owned();
    let depth = line.with_untracked(|line| line.as_ref().map_or(0, |line| line.depth));
    // A folder made here and given a file stays a folder: what a row is, it reads live.
    let branch = Signal::derive(move || {
        line.with(|line| {
            line.as_ref()
                .is_some_and(|line| !matches!(line.is, Is::File(_)))
        })
    });
    let unsaved = {
        let node = node.clone();
        Signal::derive(move || opens.with(|opens| opens.unsaved(&node)))
    };
    let fresh = {
        let node = node.clone();
        Signal::derive(move || pending.with(|pending| pending.contains(&node)))
    };
    let marks = Signal::derive(move || {
        line.with(
            |line| match line.as_ref().map(|line| (&line.is, line.replaces)) {
                Some((Is::Skill(Some(skip)), _)) => (
                    Some((skills::reason(skip).to_owned(), Tone::Bad)),
                    Some(Glyph::Failed),
                ),
                Some((Is::Skill(None), _)) if fresh.get() => (None, None),
                Some((Is::Skill(None), replaces)) => (
                    replaces.then(|| ("Replaces shared".to_owned(), Tone::Warn)),
                    Some(Glyph::Done),
                ),
                _ => (None, None),
            },
        )
    });
    let note = Signal::derive(move || marks.get().0);
    let glyph = Signal::derive(move || marks.get().1);
    // A skill says whose it is.
    let aside = (depth == 0).then(|| node.owner.words());
    let open =
        Signal::derive(move || line.with(|line| line.as_ref().is_some_and(|line| line.open)));
    let marked = {
        let node = node.clone();
        Signal::derive(move || selected.with(|selected| selected.as_ref() == Some(&node)))
    };
    let opens = {
        let node = node.clone();
        Callback::new(move |()| {
            match line.with_untracked(|line| line.as_ref().map(|line| line.is.clone())) {
                Some(Is::File(_)) => open_file.run(node.clone()),
                Some(Is::Skill(_)) => open_skill.run(node.clone()),
                Some(Is::Folder) => open_rows.update(|open| {
                    if !open.remove(&node) {
                        open.insert(node.clone());
                    }
                }),
                None => {}
            }
        })
    };
    let toggled = {
        let node = node.clone();
        Callback::new(move |shown: bool| {
            open_rows.update(|open| match shown {
                true => {
                    open.insert(node.clone());
                }
                false => {
                    open.remove(&node);
                }
            })
        })
    };
    let edits = (editable && !node.instructions()).then(|| {
        let named = node.clone();
        let title = Signal::derive(move || skills.with(|skills| skills::deleting(skills, &named)));
        edits.row(node, depth, branch, title)
    });
    view! {
        <TreeRow
            title=name
            depth=depth
            branch=branch
            directory=branch
            unsaved=unsaved
            open=open
            marked=marked
            mono=true
            note=note
            aside=aside
            glyph=glyph
            edits=edits
            on_open=Some(opens)
            on_toggle=Some(toggled)
        />
    }
}

/// Read the file `node` names for the open file `reading` was asked for.
async fn read_file(opens: RwSignal<Opens, LocalStorage>, node: Node, reading: Reading) {
    let read = match api::skill_file(&node.owner, &node.skill, &node.path).await {
        Ok((bytes, revision)) => match String::from_utf8(bytes) {
            Ok(text) => Read::Text(text, Some(revision)),
            Err(bytes) => Read::Bytes(bytes.as_bytes().len() as u64, Some(revision)),
        },
        Err(failure) => Read::Failed(failure.said()),
    };
    opens.try_update(|opens| opens.read(reading, read));
}

/// The file open: its text in the editor, saved over the revision it was read at, or what
/// it is where it is no text.
#[component]
fn FilePane(
    open: RwSignal<Opens, LocalStorage>,
    node: Node,
    refused: RwSignal<Option<String>>,
    tasks: Tasks,
) -> impl IntoView {
    let file = StoredValue::new(node.clone());
    let admin = expect_context::<Configured>().admin;
    let editable = Memo::new(move |_| file.with_value(|node| node.owner.writes(admin.get())));
    let read = move |node, reading| {
        tasks.spawn(read_file(open, node, reading));
    };
    let save = move |sent: Sent<Node, Revision>| {
        let Some(layer) = sent.key.owner.layer() else {
            return;
        };
        refused.set(None);
        tasks.spawn(async move {
            let answer = api::put_skill_file(
                layer,
                &sent.key.skill,
                &sent.key.path,
                sent.text.clone(),
                &sent.mode,
            )
            .await
            .map_err(|failure| match failure.stale() {
                true => Refused::Changed,
                false => Refused::Said(failure.said()),
            });
            if let Some(Some((node, reading))) = open.try_update(|opens| opens.settle(sent, answer))
            {
                read(node, reading);
            }
        });
    };
    let editor = FileView::new(file, open, editable, Signal::stored(None), read, save);
    let layer = match &node.owner {
        Owner::Shared => "shared".to_owned(),
        Owner::You => "yours".to_owned(),
        Owner::Account(account) => account.to_string(),
    };
    let path = format!(
        "{layer} / {} / {}",
        node.skill,
        node.path.replace('/', " / ")
    );
    let language = Language::file(&node.path);
    let href = api::skill_file_href(&node.owner, &node.skill, &node.path);
    view! {
        <section data-pane=node.skill.clone() data-skill-view="text" class="settings-skills-pane">
            {move || match editor.drawn.get() {
                Drawn::Editor => view! {
                    <CodeEditor
                        path=Some(path.clone())
                        language=language.clone()
                        file=editor.controls
                        readonly=Signal::derive(move || !editable.get())
                        text=editor.text
                        on_change=editor.typed
                    />
                }.into_any(),
                Drawn::Bytes(bytes) => view! {
                    <div class="settings-skills-binary">
                        <span class="settings-skills-binary-path">{path.clone()}</span>
                        <span class="settings-skills-binary-size">{format!("{bytes} B")}</span>
                        <Button label="Download" variant=Variant::Neutral size=Size::Toolbar icon=IconName::Download href=href.clone().map(Signal::stored) download=true/>
                    </div>
                }.into_any(),
                Drawn::Failed(said) => view! { <span class="settings-skills-unread">{said}</span> }.into_any(),
                Drawn::Loading => ().into_any(),
            }}
        </section>
    }
}
