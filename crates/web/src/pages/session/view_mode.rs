//! The preferred chat width or workbench layout changes only by an explicit toggle.

use leptos::prelude::*;
use skyhook_base::enums::NamedEnum;
use skyhook_display::product::Presentation;

use crate::components::{IconName, Segment, Segmented};
use crate::page;

trait Choice: NamedEnum + Default + Send + Sync {
    const KEY: &'static str;
    fn button(self) -> (&'static str, IconName);

    fn read() -> RwSignal<Self> {
        let saved = page::kept(Self::KEY);
        RwSignal::new(saved.as_deref().and_then(Self::parse).unwrap_or_default())
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub(super) enum Width {
    Narrow,
    #[default]
    Full,
}

impl Choice for Width {
    const KEY: &'static str = "skyhook.chat.width";

    fn button(self) -> (&'static str, IconName) {
        match self {
            Self::Narrow => ("Narrow", IconName::WidthNarrow),
            Self::Full => ("Full width", IconName::WidthFull),
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub(super) enum Layout {
    Single,
    #[default]
    Split,
}

impl Choice for Layout {
    const KEY: &'static str = "skyhook.session.layout";

    fn button(self) -> (&'static str, IconName) {
        match self {
            Self::Single => ("Single", IconName::WidthFull),
            Self::Split => ("Split", IconName::LayoutSplit),
        }
    }
}

fn toggle<T: Choice>(current: RwSignal<T>) -> impl IntoView {
    let options = T::ALL
        .iter()
        .map(|choice| {
            let (label, icon) = choice.button();
            Segment {
                icon: Some(icon),
                icon_only: true,
                ..Segment::new(choice.as_str(), label)
            }
        })
        .collect::<Vec<_>>();
    let value = Signal::derive(move || current.get().as_str().to_owned());
    let choose = move |value: String| {
        if let Some(choice) = T::parse(&value) {
            current.set(choice);
            page::keep(T::KEY, choice.as_str());
        }
    };
    view! { <Segmented options value on_change=choose/> }
}

#[derive(Clone, Copy)]
pub(super) enum ViewMode {
    Chat(RwSignal<Width>),
    Workbench {
        layout: RwSignal<Layout>,
        room: RwSignal<bool>,
    },
}

impl ViewMode {
    pub fn read(presentation: Presentation) -> Self {
        match presentation {
            Presentation::Chat => Self::Chat(Width::read()),
            Presentation::Workbench => Self::Workbench {
                layout: Layout::read(),
                room: RwSignal::new(false),
            },
        }
    }

    pub fn control(self) -> impl IntoView {
        match self {
            Self::Chat(width) => toggle(width).into_any(),
            Self::Workbench { layout, room } => {
                (move || room.get().then(|| toggle(layout))).into_any()
            }
        }
    }

    pub fn split(self) -> bool {
        matches!(self, Self::Workbench { layout, room } if room.get() && layout.get() == Layout::Split)
    }

    pub fn narrow(self) -> bool {
        matches!(self, Self::Chat(width) if width.get() == Width::Narrow)
    }
}
