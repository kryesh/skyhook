//! The account's collections and the addresses of their items under the page's base.

use std::fmt;

use crate::draft::Starter;

use skyhook_display::{
    Chats, Filter, SortKey, ViewerFacts, identity::SessionId, product::Presentation,
};

/// A link to the form for starting an item in a collection.
#[derive(Clone, Copy)]
pub struct CreateLink {
    pub label: &'static str,
    pub href: &'static str,
}

/// One account list, as the rail and the page name it and the server filters it.
pub struct Collection {
    pub path: &'static str,
    pub title: &'static str,
    pub item: &'static str,
    pub search: &'static str,
    pub create: CreateLink,
    presentation: Presentation,
}

impl Collection {
    fn starter(&self) -> Starter {
        match self.presentation {
            Presentation::Workbench => Starter::Session,
            Presentation::Chat => Starter::Chat,
        }
    }

    pub fn filter(&self) -> Filter {
        Filter {
            chats: match self.presentation {
                Presentation::Workbench => Chats::Hidden,
                Presentation::Chat => Chats::Only,
            },
            ..Filter::default()
        }
    }

    pub fn shows(&self, key: SortKey) -> bool {
        match key {
            SortKey::Product | SortKey::Place => self.presentation == Presentation::Workbench,
            SortKey::Title | SortKey::State | SortKey::LastActive => true,
        }
    }

    /// The fields the list shows and sorts by, in column order.
    pub fn columns(&self) -> impl Iterator<Item = SortKey> {
        [
            SortKey::Title,
            SortKey::Product,
            SortKey::Place,
            SortKey::State,
            SortKey::LastActive,
        ]
        .into_iter()
        .filter(|key| self.shows(*key))
    }

    pub fn untitled(&self) -> String {
        format!("Untitled {}", self.item.to_ascii_lowercase())
    }

    pub fn delete_question(&self, count: usize) -> String {
        match count {
            1 => format!("Delete this {}?", self.item.to_ascii_lowercase()),
            n => format!("Delete these {n} {}?", self.title.to_ascii_lowercase()),
        }
    }
}

pub const SESSIONS: &Collection = &Collection {
    path: "sessions",
    title: "Sessions",
    item: "Session",
    search: "Search sessions",
    create: CreateLink {
        label: "New session",
        href: "sessions/new",
    },
    presentation: Presentation::Workbench,
};

pub const CHATS: &Collection = &Collection {
    path: "chats",
    title: "Chats",
    item: "Chat",
    search: "Search chats",
    create: CreateLink {
        label: "New chat",
        href: "chats/new",
    },
    presentation: Presentation::Chat,
};

/// Which composer can take focus when a person explicitly selects a destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compose {
    Session(Detail),
    Draft(Starter),
}

impl Compose {
    pub fn at(path: &str) -> Option<Self> {
        let (place, item) = path.split_once('/')?;
        let collection = [SESSIONS, CHATS]
            .into_iter()
            .find(|list| list.path == place)?;
        if path == collection.create.href {
            return Some(Self::Draft(collection.starter()));
        }
        Some(Self::Session(Detail {
            presentation: collection.presentation,
            id: item.parse().ok()?,
        }))
    }

    pub fn detail(self) -> Option<Detail> {
        match self {
            Self::Session(detail) => Some(detail),
            Self::Draft(_) => None,
        }
    }
}

/// The conversation an item opens, under the list its product belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detail {
    pub presentation: Presentation,
    pub id: SessionId,
}

impl Detail {
    pub fn collection(self) -> &'static Collection {
        match self.presentation {
            Presentation::Workbench => SESSIONS,
            Presentation::Chat => CHATS,
        }
    }
}

impl From<&ViewerFacts> for Detail {
    fn from(facts: &ViewerFacts) -> Self {
        Self {
            id: facts.id,
            presentation: facts.catalog.profile.presentation,
        }
    }
}

impl fmt::Display for Detail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.collection().path, self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_paths_distinguish_collections_drafts_and_sessions() {
        let id = SessionId::from_bytes([7; 16]);
        for (presentation, path, starter) in [
            (Presentation::Workbench, "sessions", Starter::Session),
            (Presentation::Chat, "chats", Starter::Chat),
        ] {
            let detail = Detail { id, presentation };
            let address = format!("{path}/{id}");
            assert_eq!(detail.to_string(), address);
            assert_eq!(Compose::at(&address), Some(Compose::Session(detail)));
            assert_eq!(
                Compose::at(&format!("{path}/new")),
                Some(Compose::Draft(starter))
            );
            assert_eq!(Compose::at(path), None);
        }
        assert_eq!(Compose::at(&format!("machines/{id}")), None);
    }
}
