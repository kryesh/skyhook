use serde::{Deserialize, Serialize};

pub mod delegation;
pub mod effective;
pub mod mode;
pub mod row;
pub mod skill;

/// What a file of a skill directory or a stored row of a layer's configuration is at one
/// moment, which no other state of it is: what a save names to be refused where what it
/// saves over changed since it was read.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Revision(String);

impl Revision {
    pub fn new(revision: String) -> Self {
        Self(revision)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}
