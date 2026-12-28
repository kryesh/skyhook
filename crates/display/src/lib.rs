//! The display interface: what a front end opens sessions from, reads them through and
//! sends them its commands with. This contract defines how to interpret its data even
//! for features only one front end exposes. It holds a session's records
//! and what folding them shows, each operation a front end sends with the reply it names,
//! the wire they cross by, and the client of a session served at the other end of a
//! connection. Each request either answers is a type naming its reply, an [`Operation`];
//! performing one is the serving end's. It builds for a browser tab as well, where
//! nothing runs on another thread and the host drives the connection.
pub mod accounts;
pub mod agent;
mod catalog;
pub mod code;
pub mod codec;
pub mod config;
pub mod identity;
pub mod interaction;
pub mod job;
pub mod mcp;
mod ops;
pub mod product;
pub mod provider;
pub mod reasoning;
mod refusal;
pub mod remote;
pub mod session;
pub mod tool;
mod updates;
pub mod wire;
pub mod words;

pub use catalog::{
    Backend, Catalog, CatalogMcp, CatalogModel, Draft, DraftCatalog, DraftPlace, Listed, ModeEntry,
    ModeStatus, Offered, Offering, Picked,
};
pub use ops::account::{Account, Accounted, Described};
pub use ops::commands::{
    Activate, Begin, CancelJob, Continue, Continued, Interrupt, Note, Noted, Prompt, Rename, Rest,
    Save, SaveId, SavePiece, Saved, Scripted, SetTitle, Shutdown, StartScript, WorkspaceEdit,
};
pub use ops::files::{
    Base, Diff, Differences, Edit, Edits, FileRead, FilesPush, Find, PageEnd, READ_BYTES, ReadFile,
    Tree,
};
pub use ops::hosts::{
    Client, HostDelta, HostId, Hosts, HostsPush, Machine, MachineOwner, OutOfDate, PeerStatus,
    PeerVersion, Serving, Terminal, Visibility,
};
pub use ops::list::{
    Chats, Counting, Cursor, Direction, Filter, FilterCounts, Found, Groups, List, ListDelta,
    ListEdit, ListPage, ListPush, ListQuery, NotAPage, NotASearch, NotGroups, OnHost, Order,
    PageRows, PlaceOrder, Position, RowChange, RowDelta, Search, SessionActivity, SessionList,
    SortKey, Sorted, Start, StateGroup, Told, Window, WorkspaceScope,
};
pub use ops::logins::{
    Attempt, AttemptId, Authorizing, Checked, DeviceCode, Kept, ProviderLogin, Settle,
};
pub use ops::pages::{Report, Supplied, Survey};
pub use ops::preferences::{
    Preferences, PreferencesFor, RecentPush, Selection, SetSidebar, Sidebar,
};
pub use ops::prompts::{Answer, SetApprovals};
pub use ops::queue::{EditEnd, EditRow, Enqueue, Enqueued, FinishEdit, Queued, Withdraw};
pub use ops::reads::{
    AgentGrants, Blob, ChildPage, Grants, Inspected, JobAt, JobColumn, JobHeading, JobValue,
    JobViews, Load, Loaded, Outcome, Outline, Outlined, Output, OutputPush, Read, Replies,
    RequestAt, RequestColumn, RequestValue, SortedRow, Title, Want, shown,
};
pub use ops::sessions::{
    ClientId, Directories, Held, SessionRow, Shelter, Site, Stats, StatsList, Uprooted,
};
pub use ops::workspaces::{ForgetWorkspace, SaveWorkspace, SavedWorkspace, WorkspacePush};
pub use refusal::Refusal;
pub use updates::{Change, Closure, Growth, Missed, Piece, Refresh, Streamed, Update};

use crate::config::mode::ModeName;
use crate::identity::{AgentId, HostName, SessionId};
use crate::interaction::ApprovalMode;
use crate::product::form::ScopeReply;
use crate::tool::policy::ModeCapabilities;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use skyhook_base::path::TargetPath;
use std::collections::BTreeSet;
use std::sync::Arc;

/// One request the sessions or a viewer answers, which can cross to another process
/// through the [codec](codec) with its reply.
pub trait Operation: Serialize + DeserializeOwned + Send + 'static {
    type Reply: Serialize + DeserializeOwned + Send + 'static;
}

/// How an [`Operation`] is performed on `On`, where the sessions are.
pub trait Perform<On>: Operation {
    fn perform(self, on: &On) -> impl Future<Output = Result<Self::Reply, Refusal>> + Send;
}

/// Where a session's root works, which decides what it may do and whose leaving stops
/// it; no viewer's does, and a session nobody views closes once its work has settled. Its
/// [kind](PlaceKind) is what a catalog offers and a host's records spell.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, skyhook_base::enums::Kinds)]
#[serde(rename_all = "snake_case")]
#[kinds(name = PlaceKind, derive(Hash))]
pub enum Place {
    /// Where the front end's own process serves it, which the session stops with.
    Own,
    /// The host's own: a directory of the session's own in the process that keeps it,
    /// for a product that needs no workspace, where the host decides what the session may
    /// reach.
    Scratch,
    /// In `workspace`, a directory of a machine the host links to, where its tools run
    /// as they would on a machine of the front end's own. A new session's may be
    /// relative, which the machine resolves; the session is kept in the directory it
    /// resolved.
    Machine {
        machine: MachineId,
        workspace: TargetPath,
    },
}

/// A session rooted on a machine stays on that machine whatever it is later called.
pub use skyhook_base::machine::MachineId;

/// A session opened afresh runs as its opening's `attendance` says, until it next closes;
/// one opened already is joined as it runs, whatever the joining opening says.
#[derive(Clone, Debug, Serialize, Deserialize)]
// One opening is made for each session opened: boxing it would add an allocation for
// nothing. Allowed rather than expected, as a browser's narrower pointers keep it under.
#[allow(clippy::large_enum_variant)]
pub enum Opening {
    /// A new session of `product` in `place`, whose root starts on `choice` in `mode`,
    /// one of that catalog's modes, or with none as the launch was prepared, with the
    /// answers to the catalog's scope form when the front end sent them, starting in the
    /// approval mode `approvals` names, or in the catalog's when it names none, and
    /// getting the catalog's MCP servers `mcp` names. Where the catalog offers no choice of
    /// approval mode, an opening that names one is refused, as is one naming any where
    /// nobody attends the session. A mode is what a front end chooses of what the root
    /// may do. What it blocks, a capability the product declares or a built-in one, no
    /// agent of the session is granted: it is removed from every mode, for the root and
    /// every child, and kept with the session: a resume does not change it. Its
    /// `message`, where it carries one, is the root's first: opened, the session holds it
    /// committed, and its first turn runs on it once its host keeps the session; refused,
    /// nothing of the session is left.
    New {
        product: HostName,
        place: Place,
        scope: Option<ScopeReply>,
        choice: crate::config::delegation::ModelChoice,
        mode: Option<ModeName>,
        approvals: Option<ApprovalMode>,
        mcp: BTreeSet<String>,
        attendance: Attendance,
        blocked: ModeCapabilities,
        message: Option<FirstMessage>,
    },
    /// A kept session, which blocks what it was created blocking.
    Resume {
        session: SessionId,
        attendance: Attendance,
    },
}

/// What a new session's first message says, sent on its opening's model and in its mode.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FirstMessage {
    pub text: String,
    pub attachments: Vec<skyhook_media::Attachment>,
}

impl Opening {
    pub fn resume(session: SessionId, attendance: Attendance) -> Self {
        Self::Resume {
            session,
            attendance,
        }
    }

    pub fn attendance(&self) -> Attendance {
        match self {
            Self::New { attendance, .. } | Self::Resume { attendance, .. } => *attendance,
        }
    }
}

/// Whether a person attends the session, to answer its approvals and questions, or it
/// runs as a batch job with nobody to ask: none is asked, and every call its
/// capabilities grant runs unasked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Attendance {
    Attended,
    Batch,
}

/// What a viewer is told of its session when it opens: nothing here changes while the
/// session stays open. What does is in its [observation](session::ObservationSnapshot).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ViewerFacts {
    pub id: SessionId,
    pub root: AgentId,
    /// Why this opening can only be read, if it has no root to run on.
    pub read_only: Option<String>,
    /// What the session is offered, its product among it: its models, its modes without
    /// what it blocks, whether its approval mode is a choice, and its MCP servers.
    pub catalog: Arc<Catalog>,
    /// Whether anyone attends the session, as the opening that opened it said.
    pub attendance: Attendance,
    /// What the session blocks, as it was opened: no mode of its catalog lists any of it.
    pub blocked: tool::policy::ModeCapabilities,
    pub views: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Entry {
    /// It opened the session where the sessions are, on the root its host settled for
    /// that opening: in the own place, the opener's process.
    Launched,
    /// It joined the session open there already, rooted wherever its opener's was.
    Joined,
}

#[cfg(test)]
mod tests {
    use crate::provider::model::ModelProfile;

    pub(crate) fn decode<T: skyhook_base::decode::Decode>(
        value: serde_json::Value,
    ) -> Result<T, skyhook_config::yaml::YamlError> {
        skyhook_config::yaml::parse(&value.to_string())
    }

    pub(crate) fn limit(tokens: u64) -> std::num::NonZeroU64 {
        std::num::NonZeroU64::new(tokens).unwrap()
    }

    /// A profile with a 128k-token context and a 4k-token output limit.
    pub(crate) fn profile(model: &str, supports_images: bool) -> ModelProfile {
        ModelProfile::new(
            model.parse().unwrap(),
            None,
            limit(128_000),
            limit(4096),
            supports_images,
        )
    }

    /// A 1x1 PNG followed by `tail`, which decoding ignores: distinct tails make
    /// distinct blobs.
    pub(crate) fn png_bytes(tail: &[u8]) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(1, 1)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        [bytes.into_inner(), tail.to_vec()].concat()
    }

    /// Deterministic bytes that do not compress.
    pub(crate) fn noise_bytes() -> impl Iterator<Item = u8> {
        let mut seed = 0x2545_f491_u32;
        std::iter::repeat_with(move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed.to_le_bytes()
        })
        .flatten()
    }

    /// [`png_bytes`] as an image.
    pub(crate) async fn png(tail: &[u8]) -> skyhook_media::Image {
        skyhook_media::Image::decode(png_bytes(tail)).await.unwrap()
    }

    /// A GIF of a red frame, then a blue one.
    pub(crate) fn animated_gif() -> Vec<u8> {
        let mut animation = Vec::new();
        let frame = |color| image::Frame::new(image::RgbaImage::from_pixel(4, 2, color));
        image::codecs::gif::GifEncoder::new(&mut animation)
            .encode_frames([
                frame(image::Rgba([255, 0, 0, 255])),
                frame(image::Rgba([0, 0, 255, 255])),
            ])
            .unwrap();
        animation
    }

    pub(crate) fn envelope(
        format: crate::provider::protocol::ReplayFormat,
        model: &str,
        payload: serde_json::Value,
        binding: crate::provider::protocol::Binding,
    ) -> crate::provider::protocol::Replay {
        use crate::provider::protocol::{Provenance, Replay, Scope};
        Replay {
            provenance: Provenance {
                format,
                model: model.into(),
                scope: Scope::try_from("scope".to_owned()).unwrap(),
            },
            payload,
            binding,
        }
    }

    pub(crate) fn user(text: &str) -> crate::provider::protocol::Message {
        use crate::provider::protocol::{Message, UserContent};
        Message::User(vec![UserContent::Text { text: text.into() }])
    }
}
