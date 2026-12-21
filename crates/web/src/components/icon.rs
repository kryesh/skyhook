//! One drawing per icon, in the ink of what holds it unless a tone is given; the logo
//! among them, whose dart is always the accent.

use leptos::prelude::*;

use super::{Size, Tone};

/// Every icon the design draws.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IconName {
    Check,
    ChevronDown,
    #[default]
    ChevronRight,
    ChevronLeft,
    Close,
    Plus,
    Attach,
    Chat,
    Edit,
    Eye,
    EyeOff,
    More,
    Settings,
    Copy,
    Download,
    Rotate,
    LayoutSplit,
    WidthNarrow,
    WidthFull,
    Dot,
    Logo,
    Arc,
    Diamond,
    Square,
    Ring,
    RingDashed,
    RingSlash,
    Bars,
    SortUp,
    SortDown,
    SortBoth,
    External,
    Triangle,
    Docs,
    Link,
    Delegation,
    Layers,
    Sliders,
    Shield,
    FilePlus,
    FolderPlus,
    Trash,
    ArrowUp,
    ArrowDown,
    Sidebar,
    Bell,
    Pin,
    Clock,
}

impl IconName {
    /// The width and height of the icon's own drawing box.
    fn frame(self) -> (f64, f64) {
        match self {
            Self::ChevronDown
            | Self::ChevronRight
            | Self::ChevronLeft
            | Self::SortUp
            | Self::SortDown
            | Self::SortBoth => (10.0, 10.0),
            Self::Close | Self::Dot => (8.0, 8.0),
            Self::Chat | Self::Eye | Self::EyeOff => (16.0, 16.0),
            Self::More => (16.0, 4.0),
            Self::Edit
            | Self::Settings
            | Self::Copy
            | Self::Rotate
            | Self::Download
            | Self::Docs
            | Self::Link
            | Self::FilePlus
            | Self::FolderPlus
            | Self::Trash => (14.0, 14.0),
            Self::LayoutSplit | Self::WidthNarrow | Self::WidthFull => (16.0, 12.0),
            Self::Logo => (20.0, 20.0),
            Self::Sidebar | Self::Bell | Self::Pin | Self::Clock => (24.0, 24.0),
            _ => (12.0, 12.0),
        }
    }

    /// The drawing: a fixed string of shapes, written here and never from data.
    fn drawing(self, large: bool) -> &'static str {
        match self {
            Self::Sidebar => {
                r#"<svg viewBox="0 0 24 24" stroke="currentColor" stroke-width="1.8" fill="none" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="16" rx="2.5"/><path d="M9 4v16"/></svg>"#
            }
            Self::Bell => {
                r#"<svg viewBox="0 0 24 24" stroke="currentColor" stroke-width="1.8" fill="none" stroke-linecap="round" stroke-linejoin="round"><path d="M5 11a7 7 0 0 1 14 0c0 4 2 4 2 6H3c0-2 2-2 2-6ZM10 20q2 3 4 0M12 2v2"/></svg>"#
            }
            Self::Pin => {
                r#"<svg viewBox="0 0 24 24" stroke="currentColor" stroke-width="1.8" fill="none" stroke-linecap="round" stroke-linejoin="round"><path d="m16 3 5 5-3.2.8-4.2 5 .4 4.2-8-8 4.2.4 5-4.2zM10 14l-7 7"/></svg>"#
            }
            Self::Clock => {
                r#"<svg viewBox="0 0 24 24" stroke="currentColor" stroke-width="1.8" fill="none" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 2"/></svg>"#
            }
            Self::Check => {
                r#"<svg viewBox="0 0 12 12"><path d="M2.5 6.5 5 9l4.5-6" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/></svg>"#
            }
            Self::ChevronDown => {
                r#"<svg viewBox="0 0 10 10"><path d="M2 3.5 5 6.5 8 3.5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/></svg>"#
            }
            Self::ChevronRight => {
                r#"<svg viewBox="0 0 10 10"><path d="M3.5 2 6.5 5 3.5 8" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/></svg>"#
            }
            Self::ChevronLeft => {
                r#"<svg viewBox="0 0 10 10"><path d="M6.5 2 3.5 5 6.5 8" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/></svg>"#
            }
            Self::Close => {
                r#"<svg viewBox="0 0 8 8"><path d="M1 1l6 6M7 1 1 7" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"/></svg>"#
            }
            Self::Plus => {
                r#"<svg viewBox="0 0 12 12"><path d="M6 1v10M1 6h10" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/></svg>"#
            }
            Self::Attach => {
                r#"<svg viewBox="0 0 12 12"><path d="M10 5.5 6 9.5a2.5 2.5 0 0 1-3.5-3.5l4-4a1.7 1.7 0 0 1 2.4 2.4l-4 4" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"/></svg>"#
            }
            Self::Chat => {
                r#"<svg viewBox="0 0 16 16"><path d="M2.5 3.5h11v7h-6l-3 2.5v-2.5h-2Z" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/></svg>"#
            }
            Self::Edit => {
                r#"<svg viewBox="0 0 14 14"><path d="M2 12h2.5l7-7L9 2.5l-7 7Z" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/></svg>"#
            }
            Self::Eye => {
                r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M1.5 8S4 3.5 8 3.5 14.5 8 14.5 8 12 12.5 8 12.5 1.5 8 1.5 8Z"/><circle cx="8" cy="8" r="2"/></svg>"#
            }
            Self::EyeOff => {
                r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M6.6 3.7A6.6 6.6 0 0 1 8 3.5c4 0 6.5 4.5 6.5 4.5a11.6 11.6 0 0 1-1.7 2.2M4.3 4.9C2.5 6.1 1.5 8 1.5 8S4 12.5 8 12.5a6.4 6.4 0 0 0 3.2-.9"/><path d="M6.6 6.6a2 2 0 0 0 2.8 2.8"/><path d="M2 2l12 12"/></svg>"#
            }
            Self::More => {
                r#"<svg viewBox="0 0 16 4"><circle cx="2" cy="2" r="1.6" fill="currentColor"/><circle cx="8" cy="2" r="1.6" fill="currentColor"/><circle cx="14" cy="2" r="1.6" fill="currentColor"/></svg>"#
            }
            Self::Settings => {
                r#"<svg viewBox="0 0 14 14"><circle cx="7" cy="7" r="2.2" fill="none" stroke="currentColor" stroke-width="1.5"/><path d="M7 1.2v2M7 10.8v2M1.2 7h2M10.8 7h2M2.9 2.9l1.4 1.4M9.7 9.7l1.4 1.4M2.9 11.1l1.4-1.4M9.7 4.3l1.4-1.4" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></svg>"#
            }
            Self::Copy => {
                r#"<svg viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><rect x="4.5" y="4.5" width="8" height="8" rx="1"/><path d="M9.5 2.5v-.2a.8.8 0 0 0-.8-.8H2.3a.8.8 0 0 0-.8.8v6.4a.8.8 0 0 0 .8.8h.2"/></svg>"#
            }
            Self::Download => {
                r#"<svg viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M7 1.8v7.4M3.8 6 7 9.2 10.2 6"/><path d="M2 12.2h10"/></svg>"#
            }
            Self::FilePlus => {
                r#"<svg viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M8 1.5H3.5a1 1 0 0 0-1 1v9a1 1 0 0 0 1 1h7a1 1 0 0 0 1-1V5Z"/><path d="M8 1.5V5h3.5M7 7v4M5 9h4"/></svg>"#
            }
            Self::FolderPlus => {
                r#"<svg viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M1.5 3.5a1 1 0 0 1 1-1h3l1.5 1.5h4.5a1 1 0 0 1 1 1v6a1 1 0 0 1-1 1h-9a1 1 0 0 1-1-1Z"/><path d="M7 6v4M5 8h4"/></svg>"#
            }
            Self::ArrowUp => {
                r#"<svg viewBox="0 0 12 12" aria-hidden="true"><path d="M6 10.5V1.8M2.2 5.4 6 1.6l3.8 3.8" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/></svg>"#
            }
            Self::ArrowDown => {
                r#"<svg viewBox="0 0 12 12" aria-hidden="true"><path d="M6 1.5v8.7M2.2 6.6 6 10.4l3.8-3.8" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/></svg>"#
            }
            Self::Trash => {
                r#"<svg viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M2 3.5h10M5.5 3.5V2h3v1.5M3.5 3.5l.6 8.2a.8.8 0 0 0 .8.8h4.2a.8.8 0 0 0 .8-.8l.6-8.2M6 6v4M8 6v4"/></svg>"#
            }
            Self::Rotate => {
                r#"<svg viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M12 7a5 5 0 1 1-1.5-3.6"/><path d="M11 1.5v2.6H8.4"/></svg>"#
            }
            Self::LayoutSplit => {
                r#"<svg viewBox="0 0 16 12"><rect x="1" y="1" width="14" height="10" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.3"/><path d="M6 1v10" stroke="currentColor" stroke-width="1.3"/></svg>"#
            }
            Self::WidthNarrow => {
                r#"<svg viewBox="0 0 16 12"><rect x="1" y="1" width="14" height="10" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.3"/><rect x="5.6" y="2.8" width="4.8" height="6.4" fill="currentColor"/></svg>"#
            }
            Self::WidthFull => {
                r#"<svg viewBox="0 0 16 12"><rect x="1" y="1" width="14" height="10" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.3"/><rect x="2.6" y="2.8" width="10.8" height="6.4" fill="currentColor"/></svg>"#
            }
            Self::Dot => {
                r#"<svg viewBox="0 0 8 8"><circle cx="4" cy="4" r="4" fill="currentColor"/></svg>"#
            }
            // The logo has a detailed drawing for large uses and a simplified one for tab and
            // rail sizes.
            Self::Logo if large => {
                r#"<svg viewBox="0 0 256 256" fill="currentColor"><g transform="translate(-20.86 -0.62) scale(1.1059)"><path d="M84.2 50.5 L195.7 128 L99.1 195.4 L104.7 203.7 L220.8 128 L89.8 42.2Z"/><path class="icon-dart" d="M170.4 128 L94.2 76.6 L116 116 L50 124 L50 132 L116 140 L94.2 179.4Z"/><path d="M48.4 35.2a22 22 0 1 0 44 0a22 22 0 1 0 -44 0Z"/><path d="M78.3 207.4a12 12 0 1 0 24 0a12 12 0 1 0 -24 0Z"/><path d="M82.0 46.4a5 5 0 1 0 10 0a5 5 0 1 0 -10 0Z"/><path d="M96.9 199.6a5 5 0 1 0 10 0a5 5 0 1 0 -10 0Z"/></g></svg>"#
            }
            Self::Logo => {
                r#"<svg viewBox="0 0 64 64" fill="currentColor"><g transform="scale(0.25) translate(-39.12 -8.64) scale(1.2052)"><path d="M90.2 59.4 L188.8 128 L110.1 183.2 L120.2 198.1 L228.2 128 L100.3 44.5Z"/><path class="icon-dart" d="M154.4 128 L86.4 82.1 L100.4 128 L86.4 173.9Z"/><path d="M49.1 39.1a27 27 0 1 0 54 0a27 27 0 1 0 -54 0Z"/><path d="M94.2 199.6a15 15 0 1 0 30 0a15 15 0 1 0 -30 0Z"/></g></svg>"#
            }
            Self::Arc => {
                r#"<svg viewBox="0 0 12 12"><circle cx="6" cy="6" r="4.2" fill="none" stroke="currentColor" stroke-width="1.6" stroke-dasharray="17 9" stroke-linecap="round"/></svg>"#
            }
            Self::Diamond => {
                r#"<svg viewBox="0 0 12 12"><path d="M6 1 11 6 6 11 1 6Z" fill="currentColor"/></svg>"#
            }
            Self::Square => {
                r#"<svg viewBox="0 0 12 12"><rect x="2" y="2" width="8" height="8" fill="currentColor"/></svg>"#
            }
            Self::Ring => {
                r#"<svg viewBox="0 0 12 12"><circle cx="6" cy="6" r="4.2" fill="none" stroke="currentColor" stroke-width="1.6"/></svg>"#
            }
            Self::RingDashed => {
                r#"<svg viewBox="0 0 12 12"><circle cx="6" cy="6" r="4.2" fill="none" stroke="currentColor" stroke-width="1.6" stroke-dasharray="2.5 2.5"/></svg>"#
            }
            Self::RingSlash => {
                r#"<svg viewBox="0 0 12 12"><circle cx="6" cy="6" r="4.2" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M3.2 8.8 8.8 3.2" fill="none" stroke="currentColor" stroke-width="1.6"/></svg>"#
            }
            Self::Bars => {
                r#"<svg viewBox="0 0 12 12"><rect x="2.5" y="2" width="2.5" height="8" fill="currentColor"/><rect x="7" y="2" width="2.5" height="8" fill="currentColor"/></svg>"#
            }
            Self::SortUp => {
                r#"<svg viewBox="0 0 10 10"><path d="M2.5 6.5 5 3l2.5 3.5Z" fill="currentColor"/></svg>"#
            }
            Self::SortDown => {
                r#"<svg viewBox="0 0 10 10"><path d="M2.5 3.5 5 7l2.5-3.5Z" fill="currentColor"/></svg>"#
            }
            Self::SortBoth => {
                r#"<svg viewBox="0 0 10 10"><path d="M3 4.2 5 1.8l2 2.4ZM3 5.8 5 8.2l2-2.4Z" fill="currentColor"/></svg>"#
            }
            Self::External => {
                r#"<svg viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M5 2.5H2.5v7h7V7"/><path d="M7 1.5h3.5V5M10.5 1.5 5.5 6.5"/></svg>"#
            }
            Self::Triangle => {
                r#"<svg viewBox="0 0 12 12"><path d="M6 1.2 11.2 10.5H0.8Z" fill="currentColor"/></svg>"#
            }
            Self::Docs => {
                r#"<svg viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M2 2.5h3.5A1.5 1.5 0 0 1 7 4v8a1.2 1.2 0 0 0-1.2-1.2H2Z"/><path d="M12 2.5H8.5A1.5 1.5 0 0 0 7 4v8a1.2 1.2 0 0 1 1.2-1.2H12Z"/></svg>"#
            }
            Self::Link => {
                r#"<svg viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M6 8a2.5 2.5 0 0 0 3.5 0l2-2A2.5 2.5 0 0 0 8 2.5l-.7.7"/><path d="M8 6a2.5 2.5 0 0 0-3.5 0l-2 2A2.5 2.5 0 0 0 6 11.5l.7-.7"/></svg>"#
            }
            Self::Layers => {
                r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="m12 3 9 5-9 5-9-5zM3 12l9 5 9-5M3 16l9 5 9-5"/></svg>"#
            }
            Self::Sliders => {
                r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"><path d="M3 7h4m6 0h8M3 17h8m6 0h4"/><circle cx="10" cy="7" r="3"/><circle cx="14" cy="17" r="3"/></svg>"#
            }
            Self::Shield => {
                r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="m12 2 8 3v6c0 5-4 8-8 11-4-3-8-6-8-11V5zM9 12l2 2 4-4"/></svg>"#
            }
            Self::Delegation => {
                r#"<svg viewBox="0 0 12 12"><circle cx="3" cy="2.6" r="2" fill="currentColor"/><path d="M3 4.4v5.4h4.4M3 5.9h4.4" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round"/><circle cx="9.3" cy="5.9" r="1.7" fill="currentColor"/><circle cx="9.3" cy="9.8" r="1.7" fill="currentColor"/></svg>"#
            }
        }
    }
}

/// An icon's width: pixels, or a control step's icon token.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum IconSize {
    Px(f64),
    Step(Size),
}

impl Default for IconSize {
    fn default() -> Self {
        Self::Px(12.0)
    }
}

impl From<u32> for IconSize {
    fn from(px: u32) -> Self {
        Self::Px(f64::from(px))
    }
}

impl From<Size> for IconSize {
    fn from(step: Size) -> Self {
        Self::Step(step)
    }
}

#[component]
pub fn Icon(
    #[prop(optional, into)] icon: Signal<IconName>,
    #[prop(optional, into)] size: IconSize,
    #[prop(optional)] tone: Tone,
) -> impl IntoView {
    let dims = move || {
        let (w, h) = icon.get().frame();
        match size {
            IconSize::Px(px) => (
                format!("{px}px"),
                format!("{}px", (px * h / w * 10.0).round() / 10.0),
            ),
            IconSize::Step(step) => {
                let token = format!("var(--sk-icon-{})", step.name());
                let ratio = (h / w * 1000.0).round() / 1000.0;
                (token.clone(), format!("calc({token} * {ratio})"))
            }
        }
    };
    let large = match size {
        IconSize::Px(px) => px > 32.0,
        IconSize::Step(_) => false,
    };
    view! {
        <span
            class="icon"
            aria-hidden="true"
            style:color=tone.mark()
            style:--icon-w=move || dims().0
            style:--icon-h=move || dims().1
            inner_html=move || icon.get().drawing(large)
        ></span>
    }
}
