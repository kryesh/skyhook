//! The theme the page is drawn in: the one its reader chose, kept by this browser as its
//! notification switches are, or the system's, followed as it changes. The document's root
//! carries the theme it resolves to, which every role token reads; no component knows which
//! theme it is in.

/// The theme a reader chose.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Theme {
    Dark,
    Light,
    /// The system's, as it changes.
    #[default]
    System,
}

impl Theme {
    pub const ALL: [Self; 3] = [Self::Dark, Self::Light, Self::System];

    /// Where a browser keeps the choice.
    pub const KEY: &str = "skyhook.theme";

    pub fn words(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::System => "Match this device",
        }
    }

    /// The choice a browser keeps as `kept`: the system's where it keeps none it knows.
    pub fn kept(kept: Option<&str>) -> Self {
        match kept {
            Some("dark") => Self::Dark,
            Some("light") => Self::Light,
            _ => Self::System,
        }
    }

    /// What a browser keeps it as.
    pub fn keep(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::System => "system",
        }
    }

    /// Whether it draws light while the system's theme is light or not.
    pub fn light(self, system_light: bool) -> bool {
        match self {
            Self::Dark => false,
            Self::Light => true,
            Self::System => system_light,
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub use page::{Chosen, apply};

#[cfg(target_arch = "wasm32")]
mod page {
    use leptos::prelude::*;
    use wasm_bindgen::{JsCast as _, closure::Closure};
    use web_sys::MediaQueryListEvent;

    use super::Theme;

    /// The theme the reader chose, which the page is drawn in as it changes.
    #[derive(Clone, Copy)]
    pub struct Chosen(pub RwSignal<Theme>);

    impl Chosen {
        /// Choose `theme`, and keep it.
        pub fn choose(self, theme: Theme) {
            crate::page::keep(Theme::KEY, theme.keep());
            self.0.set(theme);
        }
    }

    /// Draw the document in the kept theme, following the system's where that is the
    /// choice, for the page's life; and give the page the choice.
    pub fn apply() {
        let chosen = RwSignal::new(Theme::kept(crate::page::kept(Theme::KEY).as_deref()));
        let query = web_sys::window().and_then(|w| {
            w.match_media("(prefers-color-scheme: light)")
                .ok()
                .flatten()
        });
        let system = RwSignal::new(query.as_ref().is_some_and(web_sys::MediaQueryList::matches));
        if let Some(query) = query {
            let changed =
                Closure::<dyn Fn(MediaQueryListEvent)>::new(move |event: MediaQueryListEvent| {
                    system.set(event.matches())
                });
            let _ =
                query.add_event_listener_with_callback("change", changed.as_ref().unchecked_ref());
            changed.forget();
        }
        Effect::new(move |_| {
            let light = chosen.get().light(system.get());
            let root = web_sys::window()
                .and_then(|window| window.document())
                .and_then(|document| document.document_element());
            if let Some(root) = root {
                let _ = root.set_attribute("data-theme", if light { "light" } else { "dark" });
            }
        });
        provide_context(Chosen(chosen));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A browser keeps each choice as it reads it back, and anything else reads as the
    /// system's; the system's theme decides only that choice.
    #[test]
    fn a_kept_choice_reads_back_and_decides_the_theme() {
        for theme in Theme::ALL {
            assert_eq!(Theme::kept(Some(theme.keep())), theme);
        }
        assert_eq!(Theme::kept(None), Theme::System);
        assert_eq!(Theme::kept(Some("sepia")), Theme::System);
        assert_eq!(
            [false, true].map(|system| Theme::ALL.map(|theme| theme.light(system))),
            [[false, true, false], [false, true, true]]
        );
    }
}
