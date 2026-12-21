use crate::codec::CodecError;
use crate::config::mode::ModeName;
use crate::identity::{HostName, SessionId};
use crate::product::Required;
use crate::provider::model::{ModelRef, ProviderName};
use crate::session::JournalFailure;
use crate::{Closure, MachineId, PlaceKind};
use serde::{Deserialize, Serialize};
use skyhook_config::target::MachineName;

/// Why a request was not answered: the one error of the interface, worded here for
/// every front end, with what a front end acts on as its data. What an error's owner
/// words crosses as its text: a session's journal failure, a decoder's reason, a
/// configuration's diagnostics, and in [`Said`](Self::Said) what else is worded where
/// it arises, such as a product's refusal and a provider's or a file's error.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, thiserror::Error)]
pub enum Refusal {
    #[error(transparent)]
    Closed(Closure),
    /// The connection to the process that performs it ended before it answered.
    #[error("The connection to the session's server ended")]
    Disconnected,
    /// A call larger than its connection carries, of this many bytes at most.
    #[error(
        "The message is larger than the {} MiB a connection carries: send fewer or smaller \
         attachments",
        .0 >> 20
    )]
    Unsent(usize),
    #[error(
        "The reply is larger than the {} MiB a connection carries: ask for less of it at once",
        .0 >> 20
    )]
    Unreplied(usize),
    /// The decoder's own reason, such as an attachment refusing its image.
    #[error("{0}")]
    Undecodable(String),
    #[error("The connection has no such viewer")]
    NoViewer,
    /// A read of a job's output starts past what the session holds of a field.
    #[error(transparent)]
    Unheld(crate::job::output::Unheld),
    #[error("the host answered another chore than the one asked")]
    Unasked,
    #[error("No {product} session in the {place} place is offered here")]
    NotOffered { product: HostName, place: PlaceKind },
    #[error("No {0} sessions are offered here")]
    NoProduct(HostName),
    #[error("Sessions here are of {own} in this process's own place, not {product} in {place}")]
    OwnOnly {
        own: HostName,
        product: HostName,
        place: PlaceKind,
    },
    #[error("No session {0} is kept here")]
    NotKept(SessionId),
    #[error(
        "This host keeps nothing for an account: provider logins, the configuration and \
         skills are where it runs"
    )]
    NoAccount,
    /// Another process holds the session open.
    #[error("session {0} is already open")]
    AlreadyOpen(SessionId),
    /// The session's journal failed, which stopped the session: it shows that itself.
    #[error("{0}")]
    JournalFailed(JournalFailure),
    #[error("unknown model `{0}`")]
    UnknownModel(ModelRef),
    #[error("unknown mode `{0}`")]
    UnknownMode(ModeName),
    #[error("unknown delegation `{0}`")]
    UnknownDelegation(crate::config::delegation::DelegationName),
    /// A launch whose root would lack what its product cannot run without.
    #[error(transparent)]
    Required(Required),
    #[error("agent turn was interrupted")]
    Interrupted,
    /// The prompt is no longer asked: another answer reached it first, or whoever asked
    /// gave up.
    #[error("The prompt was already answered or withdrawn")]
    Answered,
    #[error("The prompt asks for another kind of answer")]
    Misfit,
    #[error("This session's approval mode cannot be switched")]
    Unswitched,
    #[error("View refresh timed out")]
    RefreshTimedOut,
    /// A [`SavePiece`](crate::SavePiece) naming none of its viewer's saves in progress: its
    /// pieces stopped, or it ended.
    #[error("The save is no longer in progress: save the file again")]
    NoSave,
    #[error("This message has already been taken or removed from the queue")]
    RowTaken,
    #[error("This message is already being edited")]
    RowEditing,
    #[error("This viewer no longer holds the edit")]
    NoEdit,
    /// Whether another account has the session or nobody does is not told.
    #[error("You have no session {0}")]
    NotYours(SessionId),
    #[error("No terminal roots this session")]
    NoTerminal,
    #[error(
        "Session {session} is rooted in {workspace} on another command line or directory: \
         resume it from the command line that ran it, in that directory"
    )]
    RootedElsewhere {
        session: SessionId,
        workspace: String,
    },
    #[error("Session {session} is in the {place} place, which is not opened from here")]
    PlacedElsewhere {
        session: SessionId,
        place: PlaceKind,
    },
    #[error("You may use no machine {0}")]
    NoMachine(MachineId),
    #[error("The machine `{0}` is offline: open a session on it once its daemon is connected")]
    Offline(MachineName),
    #[error("Your sign-in has ended: sign in again")]
    SignedOut,
    #[error("The key this command line connects with was revoked")]
    KeyRevoked,
    #[error(
        "Sign `{0}` in here with a device code: a browser sign-in can only be started from a \
         tethered or attached CLI"
    )]
    DeviceCodeOnly(ProviderName),
    /// The account's configuration does not decode: its diagnostics, one a line.
    #[error("Your configuration is refused:\n{0}")]
    Misconfigured(String),
    #[error("The server could not read or keep its sessions; try again")]
    StoreFailed,
    #[error("{0}")]
    Said(String),
}

impl From<CodecError> for Refusal {
    fn from(error: CodecError) -> Self {
        match error {
            CodecError::Decode(error) => Self::Undecodable(error.to_string()),
            error @ CodecError::Encode(_) => Self::Said(error.to_string()),
        }
    }
}

/// A product's refusal, as the product words it.
impl From<Box<dyn std::error::Error + Send + Sync>> for Refusal {
    fn from(error: Box<dyn std::error::Error + Send + Sync>) -> Self {
        Self::Said(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::policy::Capability;

    /// Every reason as a person reads it, wherever it is shown, line for line: the
    /// closures and the device-code refusal are the owner's signed-off words.
    #[test]
    fn each_reason_reads_as_its_sentence() {
        let session = SessionId::from_bytes([1; 16]);
        let product: HostName = "skyhook".parse().unwrap();
        let (own, chat) = (PlaceKind::Own, "chat".parse().unwrap());
        let reasons = [
            Refusal::Closed(Closure::Stopped),
            Refusal::Closed(Closure::MachineStopped),
            Refusal::Closed(Closure::MachineRevoked),
            Refusal::Closed(Closure::Stopping),
            Refusal::Closed(Closure::Left),
            Refusal::Closed(Closure::MachineWithdrawn),
            Refusal::Closed(Closure::Revoked),
            Refusal::Closed(Closure::ClientDeleted),
            Refusal::Closed(Closure::MachineDeleted),
            Refusal::Closed(Closure::AccountDeleted),
            Refusal::Closed(Closure::Deleted),
            Refusal::DeviceCodeOnly("openai".parse().unwrap()),
            Refusal::Disconnected,
            Refusal::Unsent(16 << 20),
            Refusal::Unreplied(16 << 20),
            Refusal::NoViewer,
            Refusal::Unheld(crate::job::output::Unheld {
                field: "/result/stdout".parse().unwrap(),
                target: "build".parse().unwrap(),
                bytes: 6_000_000,
            }),
            Refusal::Unasked,
            Refusal::NotOffered {
                product: product.clone(),
                place: PlaceKind::Scratch,
            },
            Refusal::NoProduct(product.clone()),
            Refusal::OwnOnly {
                own: product,
                product: chat,
                place: PlaceKind::Machine,
            },
            Refusal::NotKept(session),
            Refusal::NoAccount,
            Refusal::AlreadyOpen(session),
            Refusal::UnknownModel("openai/gpt".parse().unwrap()),
            Refusal::UnknownMode("plan".parse().unwrap()),
            Refusal::Required(Required {
                product: "skyhook-security".parse().unwrap(),
                capabilities: crate::tool::policy::Requires::all([Capability::Agents]),
            }),
            Refusal::Interrupted,
            Refusal::Answered,
            Refusal::Misfit,
            Refusal::Unswitched,
            Refusal::RefreshTimedOut,
            Refusal::NoSave,
            Refusal::NotYours(session),
            Refusal::NoTerminal,
            Refusal::RootedElsewhere {
                session,
                workspace: "/work".to_owned(),
            },
            Refusal::PlacedElsewhere {
                session,
                place: own,
            },
            Refusal::NoMachine(MachineId(5)),
            Refusal::Offline("gpu".parse().unwrap()),
            Refusal::SignedOut,
            Refusal::KeyRevoked,
            Refusal::Misconfigured("user: `limit`: too many".to_owned()),
            Refusal::StoreFailed,
        ];
        let sentences = "\
This session was stopped
This session stopped: its machine's daemon stopped; continue it once the machine is back
This session stopped: its machine was revoked
The server is stopping: open this session again once it is back
This session stopped: the command line running it left
This session stopped: its account may no longer use its machine
This session stopped: the command line running it was revoked
This session stopped: its command line was deleted; it can be read but not run again
This session stopped: its machine was deleted; it can be read but not run again
This session's account was deleted
This session was deleted
Sign `openai` in here with a device code: a browser sign-in can only be started from a tethered or attached CLI
The connection to the session's server ended
The message is larger than the 16 MiB a connection carries: send fewer or smaller attachments
The reply is larger than the 16 MiB a connection carries: ask for less of it at once
The connection has no such viewer
The rest of /result/stdout (6000000 bytes in all) is kept on `build`, which a viewer does not reach
the host answered another chore than the one asked
No skyhook session in the scratch place is offered here
No skyhook sessions are offered here
Sessions here are of skyhook in this process's own place, not chat in machine
No session 01010101010101010101010101010101 is kept here
This host keeps nothing for an account: provider logins, the configuration and skills are where it runs
session 01010101010101010101010101010101 is already open
unknown model `openai/gpt`
unknown mode `plan`
skyhook-security cannot run without `agents`
agent turn was interrupted
The prompt was already answered or withdrawn
The prompt asks for another kind of answer
This session's approval mode cannot be switched
View refresh timed out
The save is no longer in progress: save the file again
You have no session 01010101010101010101010101010101
No terminal roots this session
Session 01010101010101010101010101010101 is rooted in /work on another command line or directory: resume it from the command line that ran it, in that directory
Session 01010101010101010101010101010101 is in the own place, which is not opened from here
You may use no machine 5
The machine `gpu` is offline: open a session on it once its daemon is connected
Your sign-in has ended: sign in again
The key this command line connects with was revoked
Your configuration is refused:
user: `limit`: too many
The server could not read or keep its sessions; try again
";
        let read: String = reasons.iter().map(|reason| format!("{reason}\n")).collect();
        assert_eq!(read, sentences);
    }
}
