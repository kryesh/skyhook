//! Personal choices for a new session and for the pickers of any session.
use crate::Place;
use crate::config::delegation::ModelChoice;
use crate::config::mode::ModeName;
use crate::identity::HostName;
use serde::{Deserialize, Serialize};

/// A terminal follows one product and workspace for all its drafts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preferences {
    pub last: Option<Selection>,
    pub recent: Vec<ModelChoice>,
    pub sidebar: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            last: None,
            recent: Vec::new(),
            sidebar: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    pub choice: ModelChoice,
    pub mode: ModeName,
}

/// A picker follows the account, not a particular product or workspace.
#[derive(Debug, Serialize, Deserialize)]
pub enum RecentPush {
    Used(ModelChoice),
    Lagged(Vec<ModelChoice>),
}

impl RecentPush {
    pub fn apply(recent: &mut Vec<ModelChoice>, change: Self) {
        match change {
            Self::Used(choice) => {
                recent.retain(|old| *old != choice);
                recent.insert(0, choice);
            }
            Self::Lagged(fresh) => *recent = fresh,
        }
    }
}

/// The account's preferences for a new session here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreferencesFor {
    pub product: HostName,
    pub place: Place,
}

#[derive(Serialize, Deserialize)]
pub struct Sidebar;

#[derive(Serialize, Deserialize)]
pub struct SetSidebar(pub bool);
