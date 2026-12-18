//! The skills of the layers the account reads, as a tree of their directories and files
//! beside the file open: each skill's directory marked usable or with why discovery skipped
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

use crate::opens::{Open, Read, Reading, Refused};
use crate::{
    api,
    components::{
        Action, Button, CodeEditor, Confirm, Glyph, IconName, Input, ListBeside, Mark, OwnerChoice,
        SettingsPaneHeader, Size, StaleNotice, Tone, TreeRow, Variant,
    },
    editor::Configured,
    entries::{Owner, Shows},
    page::Tasks,
    skills::{self, Fix, Is, Line, Node, Opens},
};

/// A name being given: to a row of the tree, or to a new skill, folder or file under one.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Naming {
    Row(Node),
    Skill(Layer),
    Folder(Node),
    File(Node),
}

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
    let selected = RwSignal::new(None::<Node>);
    let naming = RwSignal::new(None::<Naming>);
    // What is wrong with the name last given to what is being named.
    let misnamed = RwSignal::new(None::<String>);
    let deleting = RwSignal::new(None::<Node>);
    // What the server refused of the deletion last asked, said in the card that asked: one
    // card asks at a time, and its words go as it is asked again or dismissed.
    let removal = RwSignal::new(None::<String>);
    let query = RwSignal::new(String::new());
    let opens = RwSignal::new(Opens::default());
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
    Effect::new(move |_| {
        configured.tab.track();
        selected.set(None);
        opens.set(Opens::default());
        folders.set(Vec::new());
        naming.set(None);
        deleting.set(None);
        pending.set(Vec::new());
    });
    Effect::new(move |_| {
        naming.track();
        misnamed.set(None);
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
    // Whose skills the tab shows, the system's first, then the account's own, then, to an
    // admin, each other account's that holds any, in the order the skills stand.
    let owners = move || {
        let shows = Shows {
            only: None,
            tab: configured.tab.get(),
        };
        let mut owners = vec![Owner::Shared, Owner::You];
        skills.with(|skills| {
            for owner in skills.iter().map(Owner::of_skill) {
                if !owners.contains(&owner) {
                    owners.push(owner);
                }
            }
        });
        owners.retain(|owner| shows.holds(owner));
        owners
    };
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
        shown
    });
    let open_file = move |node: Node| {
        selected.set(Some(node.clone()));
        let fresh = pending.with_untracked(|pending| pending.contains(&node));
        let text = if node.instructions() {
            skills::INSTRUCTIONS
        } else {
            ""
        };
        let mut reading = None;
        opens.update(|opens| reading = opens.open(node.clone(), fresh.then(|| text.to_owned())));
        if let Some(reading) = reading {
            tasks.spawn(read_file(opens, node, reading));
        }
    };
    // The first usable skill the tab shows is open as the page opens, at its SKILL.md: of
    // the first owner shown that holds one, the first by name.
    Effect::new(move |_| {
        let owners = owners();
        if selected.with_untracked(Option::is_some) {
            return;
        }
        let first = skills.with(|skills| {
            let usable = |owner: &Owner| {
                (skills.iter())
                    .filter(|skill| Owner::of_skill(skill) == *owner && skill.state.usable())
                    .min_by(|one, other| one.name.cmp(&other.name))
            };
            let first = owners.iter().find_map(usable);
            first.map(|skill| Node::skill(Owner::of_skill(skill), &skill.name))
        });
        if let Some(first) = first {
            open_rows.update(|open| {
                open.insert(first.clone());
            });
            open_file(first.within(INSTRUCTIONS_FILE));
        }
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
    let act = move |done: Result<(), api::Failure>| {
        if let Err(failure) = done {
            refused.try_set(Some(failure.said()));
        }
    };
    let rename = move |node: Node, to: Node| {
        naming.set(None);
        refused.set(None);
        if pending.with_untracked(|pending| pending.iter().any(|held| node.holds(held))) {
            return;
        }
        let read = skills.with_untracked(|skills| skills::revision(skills, &node));
        let Some(layer) = node.owner.layer() else {
            return;
        };
        tasks.spawn(async move {
            let named = match node.path.is_empty() {
                true => &to.skill,
                false => &to.path,
            };
            let renamed =
                api::rename_skill(layer, &node.skill, &node.path, named, read.as_ref()).await;
            // What is typed in a file renamed here goes with it.
            if renamed.is_ok() {
                opens.try_update(|opens| opens.rename(|held| held.moved(&node, &to)));
                selected.try_update(|selected| {
                    if let Some(shown) = selected.as_mut() {
                        *shown = shown.moved(&node, &to);
                    }
                });
            }
            act(renamed.map(drop));
        });
    };
    let named = move |given: Naming, typed: String| {
        let made = match &given {
            Naming::Row(node) => node.renamed(&typed),
            Naming::Skill(layer) => Node::new_skill(Owner::in_layer(*layer), &typed),
            Naming::Folder(parent) | Naming::File(parent) => parent.new_within(&typed),
        };
        let made = match made {
            Ok(made) => made,
            Err(misnamed_as) => return misnamed.set(Some(misnamed_as.to_string())),
        };
        match given {
            Naming::Row(node) => return rename(node, made),
            Naming::Skill(_) => {
                let file = made.within(INSTRUCTIONS_FILE);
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
        let named = |nodes: &Vec<Node>| nodes.contains(&node);
        if pending.with_untracked(named) || folders.with_untracked(named) {
            pending.update(|pending| pending.retain(|held| !node.holds(held)));
            folders.update(|folders| folders.retain(|held| !node.holds(held)));
            return;
        }
        let Some(layer) = node.owner.layer() else {
            return;
        };
        opens.update(|opens| opens.forget(|held| node.holds(held)));
        tasks.spawn(async move {
            if let Err(failure) = api::delete_skill(layer, &node.skill, &node.path).await {
                removal.try_set(Some(failure.said()));
            }
        });
    };
    let parts = RowParts {
        selected,
        naming,
        misnamed,
        deleting,
        removal,
        skills,
        open_rows,
        named,
        remove,
        open_file,
        pending,
        opens,
    };
    // The rows of each owner's skills the tab shows as one tree, the system's first, each
    // skill saying whose it is and each row with its actions where the account writes it;
    // skipped directories only to whoever writes them. Each row is drawn once for what it
    // names, and follows what it shows.
    let layer_rows = move |owner: Owner| {
        let editable = writes(&owner);
        let lines = Memo::new(move |_| {
            let query = query.get();
            shown.with(|shown| {
                let listed = shown
                    .iter()
                    .filter(|skill| editable || skill.state.usable());
                let listed: Vec<SkillDirectory> = listed.cloned().collect();
                skills.with(|held| {
                    let replacing = |skill: &SkillDirectory| {
                        Owner::of_skill(skill) == Owner::You && skill.replaces(held)
                    };
                    let (folders, kept) = (folders.get(), opens.with(Opens::kept));
                    let shown = (&folders[..], &kept[..]);
                    open_rows.with(|open| {
                        skills::lines(&listed, shown, &owner, open, &query, &replacing)
                    })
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
    let tree = move || owners().into_iter().map(layer_rows).collect_view();
    // A new skill is named under the plus: the account's own, or, as an admin chooses, the
    // system's.
    let adding_skill = Memo::new(move |_| matches!(naming.get(), Some(Naming::Skill(_))));
    let adding = move || {
        if !adding_skill.get() {
            return None;
        }
        let layer = Signal::derive(move || match naming.get() {
            Some(Naming::Skill(layer)) => layer,
            _ => Layer::User,
        });
        let choices = vec![Layer::User, Layer::System];
        let owned = move |next| naming.set(Some(Naming::Skill(next)));
        let owners = (configured.admin.get_untracked())
            .then(|| view! { <OwnerChoice choices=choices value=layer on_change=owned/> });
        let named = Callback::new(move |name| named(Naming::Skill(layer.get_untracked()), name));
        let cancel = Callback::new(move |()| naming.set(None));
        Some(view! {
            {owners}
            <TreeRow title="" renaming=true branch=true mono=true refused=misnamed on_rename=Some(named) on_cancel=Some(cancel)/>
        })
    };
    let list = move || {
        view! {
            <div class="settings-skills-tree">
                <div class="settings-skills-find">
                    <Input value=query kind="search" placeholder="Find a file" size=Size::Row on_input=move |typed| query.set(typed)/>
                </div>
                <nav class="settings-skills-groups">
                    <span class="settings-skills-plus">
                        <Button label="Add a skill" variant=Variant::Text size=Size::Row icon=IconName::Plus on_press=move |()| naming.set(Some(Naming::Skill(Layer::User)))/>
                    </span>
                    {adding}
                    {tree}
                </nav>
            </div>
        }
    };
    // What the pane shows: drawn again as the row picked, why its skill was skipped, or the
    // file open changes, and never as a file is typed in.
    let picked = Memo::new(move |_| {
        let node = selected.get()?;
        let skip = skills.with(|skills| {
            let skill = skills
                .iter()
                .find(|skill| Owner::of_skill(skill) == node.owner && skill.name == node.skill)?;
            node.path.is_empty().then(|| skill.state.mark()).flatten()
        });
        Some((node, skip))
    });
    let open_node =
        Memo::new(move |_| opens.with(|opens| opens.shown().map(|open| open.key.clone())));
    let pane = move || {
        let (node, skip) = picked.get()?;
        let editable = writes(&node.owner);
        let status = Signal::derive(move || refused.get().map(|said| (Glyph::Failed, said)));
        Some(match skip {
            Some(skip) => {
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
                            Callback::new(move |()| naming.set(Some(Naming::Row(node.clone())))),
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
                view! {
                    <section data-pane=node.skill.clone() data-skill-view="skipped" class="settings-skills-pane">
                        <SettingsPaneHeader
                            title=node.skill.clone()
                            status=Signal::derive(move || status.get().or(Some((Glyph::Failed, reason.to_owned()))))
                            dirty=Signal::stored(false)
                            deletable=editable
                            on_delete=move |()| remove(gone.clone())
                            refused=removal
                        />
                        <div class="settings-skills-body">
                            {fixes.map(|(label, press)| view! {
                                <div role="group" class="settings-skills-fixes">
                                    <Button label=label variant=Variant::Secondary size=Size::Toolbar on_press=press/>
                                </div>
                            })}
                        </div>
                    </section>
                }.into_any()
            }
            None => {
                let node = open_node.get()?;
                view! { <FilePane open=opens skills node editable status refused tasks/> }
                    .into_any()
            }
        })
    };
    view! {
        <ListBeside list=list>
            {pane}
        </ListBeside>
    }
}

/// What a tree's rows share.
#[derive(Clone, Copy)]
struct RowParts<N, R, O>
where
    N: Fn(Naming, String) + Copy + Send + Sync + 'static,
    R: Fn(Node) + Copy + Send + Sync + 'static,
    O: Fn(Node) + Copy + Send + Sync + 'static,
{
    selected: RwSignal<Option<Node>>,
    naming: RwSignal<Option<Naming>>,
    misnamed: RwSignal<Option<String>>,
    deleting: RwSignal<Option<Node>>,
    removal: RwSignal<Option<String>>,
    skills: Memo<Vec<SkillDirectory>>,
    open_rows: RwSignal<BTreeSet<Node>>,
    named: N,
    remove: R,
    open_file: O,
    pending: RwSignal<Vec<Node>>,
    opens: RwSignal<Opens>,
}

/// A row of the tree for what `node` names, as `line` shows it: its name, its state's mark
/// and note, its actions where its layer is written, and, as it is being deleted, the
/// confirmation under it; and under a folder being given a new file or folder, that name's
/// field.
fn row<N, R, O>(
    node: Node,
    line: Memo<Option<Line>>,
    editable: bool,
    parts: RowParts<N, R, O>,
) -> impl IntoView
where
    N: Fn(Naming, String) + Copy + Send + Sync + 'static,
    R: Fn(Node) + Copy + Send + Sync + 'static,
    O: Fn(Node) + Copy + Send + Sync + 'static,
{
    let RowParts {
        selected,
        naming,
        misnamed,
        deleting,
        removal,
        skills,
        open_rows,
        named,
        remove,
        open_file,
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
    let change = {
        let node = node.clone();
        Signal::derive(move || {
            opens
                .with(|opens| opens.unsaved(&node))
                .then_some(Mark::Modified)
        })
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
    let action = |label: &str, icon: IconName, press: Callback<()>| Action {
        icon: Some(icon),
        icon_only: true,
        on_press: Some(press),
        ..Action::new(label, Variant::Ghost)
    };
    let actions = {
        let node = node.clone();
        Signal::derive(move || {
            let mut actions = Vec::new();
            if editable && branch.get() {
                let (folder, file) = (node.clone(), node.clone());
                actions.push(action(
                    "New file",
                    IconName::FilePlus,
                    Callback::new(move |()| naming.set(Some(Naming::File(file.clone())))),
                ));
                actions.push(action(
                    "New folder",
                    IconName::FolderPlus,
                    Callback::new(move |()| naming.set(Some(Naming::Folder(folder.clone())))),
                ));
            }
            if editable && !node.instructions() {
                let (renamed, gone) = (node.clone(), node.clone());
                actions.push(action(
                    "Rename",
                    IconName::Edit,
                    Callback::new(move |()| naming.set(Some(Naming::Row(renamed.clone())))),
                ));
                actions.push(action(
                    "Delete",
                    IconName::Trash,
                    Callback::new(move |()| {
                        removal.set(None);
                        deleting.set(Some(gone.clone()));
                    }),
                ));
            }
            actions
        })
    };
    let marked = {
        let node = node.clone();
        Signal::derive(move || selected.with(|selected| selected.as_ref() == Some(&node)))
    };
    let renaming = {
        let node = node.clone();
        Signal::derive(move || {
            naming.with(|naming| matches!(naming, Some(Naming::Row(at)) if *at == node))
        })
    };
    let opens = {
        let node = node.clone();
        Callback::new(move |()| {
            match line.with_untracked(|line| line.as_ref().map(|line| line.is.clone())) {
                Some(Is::File(_)) => open_file(node.clone()),
                Some(Is::Skill(Some(_))) => selected.set(Some(node.clone())),
                Some(Is::Skill(None)) => open_file(node.within(INSTRUCTIONS_FILE)),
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
    let confirm = {
        let node = node.clone();
        move || {
            (deleting.get().as_ref() == Some(&node)).then(|| {
                let (gone, named) = (node.clone(), node.clone());
                let title =
                    Signal::derive(move || skills.with(|skills| skills::deleting(skills, &named)));
                view! {
                    <Confirm
                        id=format!("delete-{}-{}", gone.skill, gone.path.replace('/', "-"))
                        title=title
                        confirm="Delete"
                        refused=removal
                        on_confirm=move |()| remove(gone.clone())
                        on_cancel=move |()| {
                            deleting.set(None);
                            removal.set(None);
                        }
                    />
                }
            })
        }
    };
    let adding = {
        let node = node.clone();
        move || {
            let kind = naming.with(|naming| match naming {
                Some(Naming::File(at)) if *at == node => Some(true),
                Some(Naming::Folder(at)) if *at == node => Some(false),
                _ => None,
            })?;
            let at = node.clone();
            Some(view! {
                <TreeRow
                    title=""
                    depth=depth + 1
                    branch=!kind
                    mono=true
                    renaming=true
                    refused=misnamed
                    on_rename=Some(Callback::new(move |name| named(if kind { Naming::File(at.clone()) } else { Naming::Folder(at.clone()) }, name)))
                    on_cancel=Some(Callback::new(move |()| naming.set(None)))
                />
            })
        }
    };
    let renamed = node.clone();
    let refused = Signal::derive(move || renaming.get().then(|| misnamed.get()).flatten());
    let asking = {
        let node = node.clone();
        Signal::derive(move || deleting.with(|asked| asked.as_ref() == Some(&node)))
    };
    view! {
        <TreeRow
            title=name
            depth=depth
            branch=branch
            directory=branch
            change=change
            open=open
            marked=marked
            mono=true
            note=note
            aside=aside
            glyph=glyph
            actions=actions
            renaming=renaming
            refused=refused
            asking=asking
            on_open=Some(opens)
            on_toggle=Some(toggled)
            on_rename=Some(Callback::new(move |to| named(Naming::Row(renamed.clone()), to)))
            on_cancel=Some(Callback::new(move |()| naming.set(None)))
        />
        {confirm}
        {adding}
    }
}

/// Read the file `node` names for the open file `reading` was asked for.
async fn read_file(opens: RwSignal<Opens>, node: Node, reading: Reading) {
    let read = match api::skill_file(&node.owner, &node.skill, &node.path).await {
        Ok((bytes, revision)) => match String::from_utf8(bytes) {
            Ok(text) => Read::Text(text, Some(revision)),
            Err(bytes) => Read::Bytes(bytes.into_bytes().len() as u64),
        },
        Err(failure) => Read::Failed(failure.said()),
    };
    opens.try_update(|opens| opens.read(reading, read));
}

/// The file open: its text in the editor, saved over the revision it was read at, or what
/// it is where it is no text.
#[component]
fn FilePane(
    open: RwSignal<Opens>,
    skills: Memo<Vec<SkillDirectory>>,
    node: Node,
    editable: bool,
    status: Signal<Option<(Glyph, String)>>,
    refused: RwSignal<Option<String>>,
    tasks: Tasks,
) -> impl IntoView {
    // What is drawn of the file: the editor, and where its cursor stands, stay as the text
    // read or its revision moves.
    let read = Memo::new(move |_| {
        open.with(|opens| {
            opens.shown().map(|open| match &open.read {
                Read::Text(..) => Read::Text(String::new(), None),
                read => read.clone(),
            })
        })
    });
    let text = Signal::derive(move || {
        open.with(|opens| opens.shown().map(|open| open.text().into_owned()))
            .unwrap_or_default()
    });
    let dirty = Signal::derive(move || open.with(|opens| opens.shown().is_some_and(Open::dirty)));
    let refusal =
        Memo::new(move |_| open.with(|opens| opens.shown().and_then(|open| open.refused.clone())));
    // A stale refusal is said in its notice, with what settles it, rather than as the state.
    let said = Signal::derive(move || {
        refusal
            .get()
            .filter(|refused| *refused != Refused::Changed)
            .map(|refused| (Glyph::Failed, refused.said()))
            .or_else(|| status.get())
    });
    // Save the file shown over the revision it was read at, or, `over` it, whatever it holds.
    let save = {
        let node = node.clone();
        move |over: bool| {
            let Some(sent) = open.try_update(|opens| opens.save()).flatten() else {
                return;
            };
            refused.set(None);
            let node = node.clone();
            // Only what the account writes is saved; another account's is read alone.
            let Some(layer) = node.owner.layer() else {
                return;
            };
            tasks.spawn(async move {
                let read = sent.over.as_ref().filter(|_| !over);
                let put =
                    api::put_skill_file(layer, &node.skill, &node.path, sent.text.clone(), read);
                let answer = put.await;
                let again = open.try_update(|opens| match answer {
                    Ok(written) => {
                        opens.saved(sent, Some(written));
                        skills.with_untracked(|skills| skills::follow(opens, skills))
                    }
                    Err(failure) => {
                        let refused = match failure.stale() {
                            true => Refused::Changed,
                            false => Refused::Said(failure.said()),
                        };
                        opens.refused(&sent, refused);
                        Vec::new()
                    }
                });
                for (node, reading) in again.unwrap_or_default() {
                    tasks.spawn(read_file(open, node, reading));
                }
            });
        }
    };
    let revert = {
        let node = node.clone();
        move |()| {
            let mut reading = None;
            open.update(|opens| reading = opens.revert());
            if let Some(reading) = reading {
                tasks.spawn(read_file(open, node.clone(), reading));
            }
        }
    };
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
    let typed = {
        let node = node.clone();
        move |next: String| {
            if let Some(Some(reading)) = open.try_update(|opens| opens.typed(&node, next)) {
                tasks.spawn(read_file(open, node.clone(), reading));
            }
        }
    };
    let body = move || {
        match read.get() {
        Some(Read::Text(..)) => view! {
            <CodeEditor
                path=Some(path.clone())
                language=language.clone()
                cursor=true
                readonly=!editable
                text=text
                on_change=typed.clone()
            />
        }.into_any(),
        Some(Read::Bytes(bytes)) => view! {
            <div class="settings-skills-binary">
                <span class="settings-skills-binary-path">{path.clone()}</span>
                <span class="settings-skills-binary-size">{format!("{bytes} B")}</span>
                <Button label="Download" variant=Variant::Neutral size=Size::Toolbar icon=IconName::Download href=href.clone().map(Signal::stored) download=true/>
            </div>
        }.into_any(),
        Some(Read::Failed(said)) => view! { <span class="settings-skills-unread">{said}</span> }.into_any(),
        _ => ().into_any(),
    }
    };
    view! {
        <section data-pane=node.skill.clone() data-skill-view="text" class="settings-skills-pane">
            <SettingsPaneHeader
                title=node.skill.clone()
                status=said
                dirty=Signal::derive(move || editable && dirty.get())
                deletable=false
                on_save={
                    let save = save.clone();
                    move |()| save(false)
                }
                on_revert=revert.clone()
            />
            {move || (refusal.get() == Some(Refused::Changed)).then(|| {
                let (save, revert) = (save.clone(), revert.clone());
                view! { <StaleNotice said=Refused::Changed.said() on_overwrite=move |()| save(true) on_reload=move |()| revert(())/> }
            })}
            <div class="settings-skills-body">{body}</div>
        </section>
    }
}
