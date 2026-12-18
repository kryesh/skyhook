//! Agent tree, details and progress reported to a parent.
use indexmap::IndexMap;
use skyhook_base::job::JobId;
use skyhook_display::config::mode::ModeName;
use skyhook_display::identity::AgentId;
use skyhook_display::job::AgentMessage;
use skyhook_display::session::{AgentDisplayState, WaitReason};
use skyhook_display::session::{
    EventRecord, JobEvent, Message, ObservationSnapshot, Outlines, SessionEvent, UserPart,
};
use skyhook_display::tool::policy::CapabilitySet;
use skyhook_display::{AgentGrants, CatalogMcp};
use std::collections::HashSet;

use super::counted;
use crate::conversation::standing::Server;

/// A visible agent. Each guide continues a vertical line to a later sibling at that depth;
/// the last guide also joins this row to its parent, even if the line stops here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
    pub agent: AgentId,
    pub source: usize,
    pub guides: Vec<bool>,
    pub fold: Fold,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fold {
    Leaf,
    Open,
    Closed { hidden: usize, asking: bool },
}

impl Fold {
    pub fn expanded(self) -> Option<bool> {
        match self {
            Self::Leaf => None,
            Self::Open => Some(true),
            Self::Closed { .. } => Some(false),
        }
    }
}

/// Outline order puts every subtree immediately after its parent, including new arrivals
/// under a closed branch. Only the outermost closed branch receives their count and mark.
pub fn tree<'a>(
    agents: impl Iterator<Item = (&'a AgentId, &'a AgentDisplayState)>,
    closed: &HashSet<AgentId>,
) -> Vec<Branch> {
    let mut rows = Vec::<Branch>::new();
    let mut agents = agents.enumerate().peekable();
    while let Some((source, (agent, _))) = agents.next() {
        let depth = agent.depth();
        // Carry the line back through the preceding sibling's entire visible subtree.
        for row in rows.iter_mut().rev() {
            if row.agent.depth() < depth {
                break;
            }
            row.guides[depth - 1] = true;
            if row.agent.depth() == depth {
                break;
            }
        }
        let below = |(_, (next, _)): &(usize, (&AgentId, &AgentDisplayState))| next.depth() > depth;
        let fold = if !agents.peek().is_some_and(below) {
            Fold::Leaf
        } else if closed.contains(agent) {
            let mut hidden = 0;
            let mut asking = false;
            while let Some((_, (_, standing))) = agents.next_if(below) {
                hidden += 1;
                asking |= matches!(
                    standing,
                    AgentDisplayState::Waiting(WaitReason::Input | WaitReason::Permission)
                );
            }
            Fold::Closed { hidden, asking }
        } else {
            Fold::Open
        };
        rows.push(Branch {
            agent: agent.clone(),
            source,
            guides: vec![false; depth],
            fold,
        });
    }
    rows
}

#[derive(Clone, Copy)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Watch(AgentId),
    Toggle,
}

/// Travel only through visible rows. Left and right change disclosure before moving.
pub fn navigate(rows: &[Branch], at: usize, direction: Direction) -> Option<Step> {
    let row = rows.get(at)?;
    let next = match direction {
        Direction::Up => rows.get(at.checked_sub(1)?)?,
        Direction::Down => rows.get(at + 1)?,
        Direction::Home => rows.first()?,
        Direction::End => rows.last()?,
        Direction::Left => match row.fold {
            Fold::Open => return Some(Step::Toggle),
            _ => return row.agent.parent().map(Step::Watch),
        },
        Direction::Right => match row.fold {
            Fold::Closed { .. } => return Some(Step::Toggle),
            Fold::Open => rows.get(at + 1)?,
            Fold::Leaf => return None,
        },
    };
    Some(Step::Watch(next.agent.clone()))
}

/// What the child agent a job runs told its owner, as a pane holds it: the replies a read of
/// them answered, and those its owner was told while that read was under way or since, each
/// once, by the message it was committed as, whichever came first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Told(Vec<(i64, AgentMessage)>);

impl Told {
    /// Each reply, with when (epoch milliseconds) it was said.
    pub fn replies(&self) -> &[(i64, AgentMessage)] {
        &self.0
    }

    /// Hold the replies `record`, a record of the session's, tells the owner of `job`.
    pub fn fold(&mut self, record: &EventRecord, job: JobId) {
        let SessionEvent::MessageCommitted {
            message: Message::User(parts),
        } = &record.event
        else {
            return;
        };
        let events = parts.iter().flat_map(|part| match part {
            UserPart::JobEvents { events } => events.as_slice(),
            _ => &[],
        });
        for event in events {
            if let JobEvent::Message(message) = event
                && message.id == job
                && !self.holds(message)
            {
                self.0.push((record.timestamp_millis, message.clone()));
            }
        }
    }

    /// Hold `replies`, what a read of them answered, in their order, ahead of those it does
    /// not hold.
    pub fn answered(&mut self, replies: Vec<(i64, AgentMessage)>) {
        let told = std::mem::replace(&mut self.0, replies);
        for (at, message) in told {
            if !self.holds(&message) {
                self.0.push((at, message));
            }
        }
    }

    fn holds(&self, message: &AgentMessage) -> bool {
        (self.0.iter()).any(|(_, held)| held.message == message.message)
    }
}

/// The agents `agent` started itself.
pub fn children<'a>(
    agent: &'a AgentId,
    outlines: &'a Outlines,
) -> impl Iterator<Item = &'a AgentId> {
    (outlines.iter())
        .map(|(child, _)| child)
        .filter(move |child| child.parent().as_ref() == Some(agent))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Availability {
    Current,
    Added,
    Removed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpRow {
    pub name: String,
    pub status: Server,
    pub availability: Availability,
}

/// Only the root has grants in `sent`. Even its current mode can change what it holds
/// on send, if the session reopened with a new definition under the same name.
pub fn mcp_servers(
    catalog: &IndexMap<String, CatalogMcp>,
    snapshot: &ObservationSnapshot,
    grants: &AgentGrants,
    next: Option<&ModeName>,
) -> Vec<McpRow> {
    let Some(running) = &grants.running else {
        return Vec::new();
    };
    let pending = next.and_then(|mode| grants.sent.get(mode));
    catalog
        .iter()
        .filter_map(|(name, server)| {
            let status = snapshot.mcp.get(name)?;
            let permits = |set: &CapabilitySet| server.requires.iter().all(|cap| set.contains(cap));
            let availability = match (permits(running), pending.map(permits)) {
                (false, Some(true)) => Availability::Added,
                (true, Some(false)) => Availability::Removed,
                (true, _) => Availability::Current,
                _ => return None,
            };
            Some(McpRow {
                name: name.clone(),
                status: Server::of(status),
                availability,
            })
        })
        .collect()
}

/// What `agent` has done so far, each count it has any of: its requests, the jobs that ran
/// a tool for it and the agents it started, as `4 requests · 2 commands · 1 child`.
pub fn so_far(agent: &AgentId, snapshot: &ObservationSnapshot, outlines: &Outlines) -> String {
    let requests = (snapshot.requests.latest(agent))
        .and_then(|latest| snapshot.requests.get(latest))
        .map_or(0, |request| request.number.0.get());
    let commands = snapshot
        .views
        .jobs
        .get(agent)
        .map_or(0, |tally| tally.tools);
    let started = children(agent, outlines).count() as u64;
    let parts = [
        (requests, "request", "requests"),
        (commands, "command", "commands"),
        (started, "child", "children"),
    ];
    (parts.into_iter())
        .filter(|(n, ..)| *n > 0)
        .map(|(n, one, many)| counted(n, one, many))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// What cancelling the job that runs an agent is called, by how many agents it started.
pub fn cancel_words(started: usize) -> &'static str {
    match started {
        0 => "Cancel it",
        1 => "Cancel it and its child",
        _ => "Cancel it and its children",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::tests;
    use skyhook_display::session::{AgentOutline, AgentSummary, AgentsPage};
    use skyhook_display::session::{JobTally, RecordSeq};
    use skyhook_display::tool::policy::Capability;
    use skyhook_tools::target::ExecutionLocation;

    #[test]
    fn guides_cross_subtrees_and_folds_keep_their_own_state() {
        use Direction::{Down, End, Home, Left, Right, Up};
        use Step::{Toggle, Watch};

        let root = tests::root();
        let first = root.child(1);
        let child = first.child(1);
        let agents = [
            (&root, AgentDisplayState::Ready),
            (&first, AgentDisplayState::Ready),
            (&child, AgentDisplayState::Ready),
            (
                &child.child(1),
                AgentDisplayState::Waiting(WaitReason::Input),
            ),
            (&first.child(2), AgentDisplayState::Ready),
            (&root.child(2), AgentDisplayState::Ready),
        ];
        let draw =
            |closed: &HashSet<_>| tree(agents.iter().map(|(id, state)| (*id, state)), closed);
        let rows = draw(&HashSet::new());
        assert_eq!(rows[0].fold, Fold::Open);
        assert_eq!(rows[3].guides, [true, true, false]);
        assert_eq!(rows[4].guides, [true, false]);
        assert_eq!(rows[5].guides, [false]);
        assert_eq!(navigate(&rows, 0, Right), Some(Watch(first.clone())));
        assert_eq!(navigate(&rows, 1, Left), Some(Toggle));
        assert_eq!(navigate(&rows, 3, Right), None);

        let mut closed = HashSet::from([first.clone(), child.clone()]);
        let rows = draw(&closed);
        assert_eq!(
            rows[1].fold,
            Fold::Closed {
                hidden: 3,
                asking: true
            }
        );
        assert_eq!(rows[2].source, 5);
        assert_eq!(navigate(&rows, 1, Right), Some(Toggle));
        assert_eq!(navigate(&rows, 1, Left), Some(Watch(root.clone())));
        assert_eq!(navigate(&rows, 1, Down), Some(Watch(root.child(2))));
        assert_eq!(navigate(&rows, 2, Up), Some(Watch(first.clone())));
        assert_eq!(navigate(&rows, 1, Home), Some(Watch(root.clone())));
        assert_eq!(navigate(&rows, 0, End), Some(Watch(root.child(2))));
        closed.remove(&first);
        let rows = draw(&closed);
        assert_eq!(
            rows[2].fold,
            Fold::Closed {
                hidden: 1,
                asking: true
            }
        );
        assert_eq!(rows[2].guides, [true, true]);
    }

    #[test]
    fn mcp_servers_compare_the_session_grants_for_the_selected_mode() {
        use Availability::{Added, Current, Removed};
        use Capability::{Mcp, Read, Write};
        use skyhook_display::mcp::McpServerStatus;

        let server = |name: &str, requires: Vec<Capability>| {
            (
                name.to_owned(),
                CatalogMcp {
                    requires: requires.into_iter().collect(),
                    default: Default::default(),
                },
            )
        };
        let catalog = IndexMap::from([
            server("common", vec![Mcp]),
            server("reader", vec![Mcp, Read]),
            server("writer", vec![Mcp, Write]),
            server("both", vec![Mcp, Read, Write]),
            server("outside-session", vec![Mcp]),
        ]);
        let mut snapshot = ObservationSnapshot::default();
        for name in ["common", "reader", "writer", "both"] {
            snapshot
                .mcp
                .insert(name.to_owned(), McpServerStatus::Unstarted);
        }
        let mode: ModeName = "tools".parse().unwrap();
        let mut grants = AgentGrants {
            running: Some([Mcp, Read].into_iter().collect()),
            sent: IndexMap::from([
                (mode.clone(), [Mcp, Write].into_iter().collect()),
                ("quiet".parse().unwrap(), CapabilitySet::empty()),
            ]),
        };
        let listed = |grants: &AgentGrants, next: &ModeName| {
            mcp_servers(&catalog, &snapshot, grants, Some(next))
                .into_iter()
                .map(|row| (row.name, row.availability))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            listed(&grants, &mode),
            [
                ("common".to_owned(), Current),
                ("reader".to_owned(), Removed),
                ("writer".to_owned(), Added),
            ]
        );
        assert_eq!(
            listed(&grants, &"quiet".parse().unwrap()),
            [
                ("common".to_owned(), Removed),
                ("reader".to_owned(), Removed),
            ]
        );
        // A child has no changes on send, whatever mode the root picked.
        grants.sent.clear();
        assert_eq!(
            listed(&grants, &mode),
            [
                ("common".to_owned(), Current),
                ("reader".to_owned(), Current),
            ]
        );
    }

    /// So far counts each kind its agent has any of, its own children alone among the
    /// agents, and cancelling names what goes with it by how many it started.
    #[test]
    fn so_far_counts_what_there_is_and_cancelling_names_the_children() {
        let root = tests::root();
        let outline = AgentOutline {
            model: "stand/deep".parse().unwrap(),
            delegation: None,
            mode: None,
            capabilities: CapabilitySet::empty(),
            location: ExecutionLocation::root("/w".into()),
            owner_job: None,
            brief: None,
            todos: Vec::new(),
        };
        let mut snapshot = ObservationSnapshot::default();
        assert_eq!(so_far(&root, &snapshot, &Outlines::default()), "");
        let started = [root.child(1), root.child(2), root.child(1).child(1)];
        let outlines = Outlines::read(AgentsPage {
            through: Default::default(),
            agents: (started.into_iter())
                .map(|agent| AgentSummary {
                    agent,
                    outline: outline.clone(),
                    finished: None,
                    turn: None,
                })
                .collect(),
        });
        let tally = JobTally { roots: 3, tools: 1 };
        snapshot.views.jobs.insert(root.clone(), tally);
        assert_eq!(
            so_far(&root, &snapshot, &outlines),
            "1 command · 2 children"
        );
        let started = children(&root, &outlines).count();
        let said = [cancel_words(0), cancel_words(1), cancel_words(started)];
        assert_eq!(
            said,
            [
                "Cancel it",
                "Cancel it and its child",
                "Cancel it and its children"
            ]
        );
    }

    /// A reply its owner was told while the read of the replies was under way, or after,
    /// is held once whichever arrives first; one the read did not answer stays after those
    /// it did.
    #[test]
    fn a_reply_is_held_once_whether_its_push_or_the_read_comes_first() {
        let job = JobId::new(7).unwrap();
        let reply = |seq: u64, text: &str| AgentMessage {
            id: job,
            name: None,
            message: RecordSeq::new(seq).message(),
            text: text.to_owned(),
        };
        let delivered = |at: u64, replies: Vec<AgentMessage>| {
            let events = replies.into_iter().map(JobEvent::Message).collect();
            let message = Message::User(vec![UserPart::JobEvents { events }]);
            tests::record(at, SessionEvent::MessageCommitted { message })
        };
        let answer = vec![(1, reply(10, "first")), (2, reply(11, "second"))];
        let pushes = [
            delivered(20, vec![reply(11, "second")]),
            delivered(21, vec![reply(12, "third")]),
        ];
        let mut pushed_first = Told::default();
        pushes.iter().for_each(|push| pushed_first.fold(push, job));
        pushed_first.answered(answer.clone());
        let mut read_first = Told::default();
        read_first.answered(answer);
        pushes.iter().for_each(|push| read_first.fold(push, job));
        let texts = |told: &Told| {
            (told.replies().iter())
                .map(|(_, message)| message.text.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(texts(&pushed_first), ["first", "second", "third"]);
        assert_eq!(texts(&read_first), texts(&pushed_first));
    }
}
