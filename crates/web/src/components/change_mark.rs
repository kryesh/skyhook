//! A file's change in the root's tree: its letter, in the change's tone.

use leptos::prelude::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mark {
    #[default]
    Modified,
    Added,
    Deleted,
    /// Named by neither `HEAD` nor the index.
    Untracked,
}

impl Mark {
    fn letter(self) -> &'static str {
        match self {
            Self::Modified => "M",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Untracked => "U",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Modified => "modified",
            Self::Added => "added",
            Self::Deleted => "deleted",
            Self::Untracked => "untracked",
        }
    }

    fn words(self) -> &'static str {
        match self {
            Self::Modified => "Modified",
            Self::Added => "Added",
            Self::Deleted => "Deleted",
            Self::Untracked => "Not tracked",
        }
    }
}

/// How a file differs from `HEAD`, as the root reads it, marked.
impl From<skyhook_root::Mark> for Mark {
    fn from(mark: skyhook_root::Mark) -> Self {
        match mark {
            skyhook_root::Mark::Modified => Self::Modified,
            skyhook_root::Mark::Added => Self::Added,
            skyhook_root::Mark::Deleted => Self::Deleted,
            skyhook_root::Mark::Untracked => Self::Untracked,
        }
    }
}

#[component]
pub fn ChangeMark(
    #[prop(optional)] mark: Mark,
    /// What the mark stands for, where the change's own word is not enough.
    #[prop(optional, into)]
    title: Option<String>,
) -> impl IntoView {
    let title = title.filter(|title| !title.is_empty());
    let title = title.unwrap_or_else(|| mark.words().to_owned());
    let class = format!("change-mark change-mark-{}", mark.name());
    view! {
        <span title=title class=class>{mark.letter()}</span>
    }
}
