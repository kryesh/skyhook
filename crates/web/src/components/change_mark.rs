//! A file's change in the root's tree: its letter, in the change's tone.

use leptos::prelude::*;

use super::Tone;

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

    pub fn tone(self) -> Tone {
        match self {
            Self::Modified => Tone::Warn,
            Self::Added | Self::Untracked => Tone::Good,
            Self::Deleted => Tone::Bad,
        }
    }

    pub fn words(self) -> &'static str {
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
pub fn ChangeMark(#[prop(optional)] mark: Mark) -> impl IntoView {
    view! {
        <span title=mark.words() class="change-mark" style:color=mark.tone().ink()>{mark.letter()}</span>
    }
}
