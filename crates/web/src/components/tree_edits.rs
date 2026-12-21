//! The same file and folder actions in every explorer. A tree owns one name field and
//! one delete question; the explorer supplies its keys and what committing an edit does.

use leptos::prelude::*;

use super::{Action, Confirm, IconName, TreeRow, Variant};

#[derive(Clone, PartialEq, Eq)]
pub enum Naming<K, R = !> {
    Row(K),
    File(K),
    Folder(K),
    /// A new tree root, where the explorer offers one.
    Root(R),
}

pub struct TreeEditState<K: 'static, R: 'static = !> {
    pub naming: RwSignal<Option<Naming<K, R>>>,
    pub misnamed: RwSignal<Option<String>>,
    pub deleting: RwSignal<Option<K>>,
    pub removal: RwSignal<Option<String>>,
}

impl<K, R> Copy for TreeEditState<K, R> {}
impl<K, R> Clone for TreeEditState<K, R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K: Send + Sync, R: Send + Sync> TreeEditState<K, R> {
    pub fn new() -> Self {
        let naming = RwSignal::new(None);
        let misnamed = RwSignal::new(None);
        // A refusal belongs only to the name field that asked.
        Effect::new(move |_| {
            naming.track();
            misnamed.set(None);
        });
        Self {
            naming,
            misnamed,
            deleting: RwSignal::new(None),
            removal: RwSignal::new(None),
        }
    }
}

pub struct TreeEdits<K: 'static, R: 'static = !> {
    pub state: TreeEditState<K, R>,
    pub named: Callback<(Naming<K, R>, String)>,
    pub remove: Callback<K>,
}

impl<K, R> Copy for TreeEdits<K, R> {}
impl<K, R> Clone for TreeEdits<K, R> {
    fn clone(&self) -> Self {
        *self
    }
}

/// The controls belonging to one editable row, including what opens beneath it.
#[derive(Default)]
pub struct RowEdits {
    pub actions: Signal<Vec<Action>>,
    pub asking: Signal<bool>,
    pub renaming: Signal<bool>,
    pub refused: Signal<Option<String>>,
    pub rename: Option<Callback<String>>,
    pub cancel: Option<Callback<()>>,
    pub below: Option<AnyView>,
}

fn action(label: &str, icon: IconName, press: impl Fn(()) + Send + Sync + 'static) -> Action {
    Action {
        icon: Some(icon),
        icon_only: true,
        on_press: Some(Callback::new(press)),
        ..Action::new(label, Variant::Ghost)
    }
}

impl<K, R> TreeEdits<K, R>
where
    K: Clone + PartialEq + Send + Sync + 'static,
    R: Clone + Send + Sync + 'static,
{
    /// Also used above the rows for an explorer whose root has no row of its own.
    pub fn additions(self, parent: K) -> [Action; 2] {
        let file = parent.clone();
        [
            action("New file", IconName::FilePlus, move |()| {
                self.state.naming.set(Some(Naming::File(file.clone())))
            }),
            action("New folder", IconName::FolderPlus, move |()| {
                self.state.naming.set(Some(Naming::Folder(parent.clone())))
            }),
        ]
    }

    /// A name at the root or beneath a folder. Read the root at commit time: an
    /// explorer can change which root it adds to without replacing the field.
    pub fn field(self, depth: usize, folder: bool) -> impl IntoView {
        let edits = RowEdits {
            renaming: true.into(),
            refused: self.state.misnamed.into(),
            rename: Some(Callback::new(move |name| {
                if let Some(given) = self.state.naming.get_untracked() {
                    self.named.run((given, name));
                }
            })),
            cancel: Some(Callback::new(move |()| self.state.naming.set(None))),
            ..RowEdits::default()
        };
        view! { <TreeRow title="" depth=depth branch=folder mono=true edits=Some(edits)/> }
    }

    pub fn adding(self, parent: K, depth: usize) -> impl IntoView {
        move || {
            let folder = self.state.naming.with(|naming| match naming {
                Some(Naming::File(at)) if *at == parent => Some(false),
                Some(Naming::Folder(at)) if *at == parent => Some(true),
                _ => None,
            })?;
            Some(self.field(depth, folder))
        }
    }

    /// Only folders offer additions. A protected file (such as a skill's instructions)
    /// or a read-only tree supplies no edits at all.
    pub fn row(
        self,
        key: K,
        depth: usize,
        branch: Signal<bool>,
        title: Signal<String>,
    ) -> RowEdits {
        let TreeEditState {
            naming,
            misnamed,
            deleting,
            removal,
        } = self.state;
        let at = StoredValue::new(key.clone());
        let actions = Signal::derive(move || {
            let mut actions = Vec::new();
            if branch.get() {
                actions.extend(self.additions(at.get_value()));
            }
            actions.push(action("Rename", IconName::Edit, move |()| {
                naming.set(Some(Naming::Row(at.get_value())))
            }));
            actions.push(action("Delete", IconName::Trash, move |()| {
                removal.set(None);
                deleting.set(Some(at.get_value()));
            }));
            actions
        });
        let renaming = Signal::derive(move || {
            naming.with(|name| matches!(name, Some(Naming::Row(k)) if at.with_value(|at| k == at)))
        });
        let asking = Signal::derive(move || {
            deleting.with(|gone| at.with_value(|at| gone.as_ref() == Some(at)))
        });
        let confirm = move || {
            asking.get().then(|| {
                view! {
                    <Confirm
                        id="delete-tree-row"
                        title=title
                        confirm="Delete"
                        refused=removal
                        on_confirm=move |()| self.remove.run(at.get_value())
                        on_cancel=move |()| {
                            deleting.set(None);
                            removal.set(None);
                        }
                    />
                }
            })
        };
        RowEdits {
            actions,
            asking,
            renaming,
            refused: misnamed.into(),
            rename: Some(Callback::new(move |to| {
                self.named.run((Naming::Row(at.get_value()), to))
            })),
            cancel: Some(Callback::new(move |()| naming.set(None))),
            below: Some(view! { {confirm} {self.adding(key, depth + 1)} }.into_any()),
        }
    }
}
