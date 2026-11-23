//! What a front end asks of the sessions a launch keeps.
use crate::identity::{HostName, SessionId};
use crate::session::{SessionSummary, stats::SessionStats};
use crate::{Machine, MachineId, Operation};
use serde::{Deserialize, Serialize};
use skyhook_worker::op::TargetPath;

/// The saved sessions, read without opening any: each as its journal leaves it, but one
/// open here as its session holds it now.
#[derive(Serialize, Deserialize)]
pub struct List;

#[derive(Serialize, Deserialize)]
pub struct SessionRow {
    pub id: SessionId,
    pub product: HostName,
    pub site: Site,
    pub summary: SessionSummary,
    pub held: Held,
}

/// Where a saved session's root works, as a person knows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Site {
    /// The own place of the process the front end opens its sessions in.
    Own,
    Scratch,
    /// In `workspace` on `machine`, named while the account may use it.
    Machine {
        machine: MachineId,
        name: Option<String>,
        workspace: TargetPath,
    },
    /// In the own place of a command line, in the directory its terminal served.
    Client {
        client: ClientId,
        name: String,
        workspace: String,
    },
    /// On a machine or a command line that was deleted: it is read, and never runs again.
    Deleted(Uprooted),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Uprooted {
    Machine,
    Client,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClientId(pub i64);

/// Who held a saved session open when the list was read: only a hint, as opening
/// decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Held {
    Free,
    /// Open in this process: opening it joins it, or waits for it to close.
    Here,
    Elsewhere,
    /// Its lock could not be read.
    Unknown,
}

impl Operation for List {
    type Reply = Vec<SessionRow>;
}

/// The accounting of one saved session, read without opening it.
#[derive(Serialize, Deserialize)]
pub struct Stats {
    pub session: SessionId,
}

impl Operation for Stats {
    type Reply = SessionStats;
}

/// The accounting of every saved session, read without opening any: one whose journal
/// cannot be read is left out, as the list leaves it out.
#[derive(Serialize, Deserialize)]
pub struct StatsList;

impl Operation for StatsList {
    type Reply = Vec<SessionStats>;
}

/// The machines a new session may be rooted on, as they are now.
#[derive(Serialize, Deserialize)]
pub struct Machines;

impl Operation for Machines {
    type Reply = Vec<Machine>;
}
