//! What a front end shows of the rows it lists: a session's line (its title, its product,
//! its state in words, where it runs and when it was last active), a host's row, and a
//! host's sessions by the directory they work in, and which changes of a row a person is
//! told of. One vocabulary, which every list of
//! sessions and every host's view draws from. What depends on the time is said at the
//! time it is drawn, so a line changes only as its session or its host does.
mod collection;
pub mod host;
pub mod load;
pub mod moment;

pub use collection::{CHATS, Collection, CreateLink, Detail, SESSIONS};

use std::{cmp::Reverse, collections::BTreeMap};

use indexmap::IndexMap;
use skyhook_display::product::{Badge, Presentation};

use crate::markdown;
use skyhook_display::job::JobState;
use skyhook_display::session::{RootTurn, TurnFailure};
use skyhook_display::words;
use skyhook_display::{HostId, Offered, SessionRow, Shelter, Site};

/// Where a session's row stands, as its mark draws it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Standing {
    /// It asks what nobody has answered.
    NeedsYou,
    Working,
    /// Its root's turn failed.
    Failed,
    /// Its root's turn was interrupted or cancelled.
    Stopped,
    Idle,
    /// The machine or command line it runs on is offline, or was revoked.
    Waiting,
}

impl Standing {
    /// Where a session stands whose root's turn stopped as `failure`.
    pub fn stopped(failure: &TurnFailure) -> Self {
        match failure.ended() {
            JobState::Failed => Self::Failed,
            _ => Self::Stopped,
        }
    }
}

/// Why the host a session runs on cannot run it now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Away {
    Offline,
    /// It was revoked: its sessions are not run again there.
    Revoked,
}

/// What a session's state says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Said {
    Words(String),
    /// Working since this moment (epoch milliseconds): how long is said at the time.
    Working {
        since: i64,
    },
}

/// A session's row as a list shows it: its standing and the words for it, where it runs,
/// and when it was last active.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub standing: Standing,
    pub said: Said,
    pub place: Shelter,
    /// When it was last active (epoch milliseconds).
    pub last: i64,
}

impl Shown {
    /// `row` as a list shows it where the host it runs on is `away` or not. What it asks
    /// comes first, whatever its turn; a session whose host was deleted is read and never
    /// runs again; a session waits for its host while that is offline, and says so where
    /// it was revoked.
    pub fn of(row: &SessionRow, away: Option<Away>) -> Self {
        let summary = &row.summary;
        let asking = summary.asking;
        let mut asked = Vec::new();
        match asking.approvals {
            0 => {}
            1 => asked.push("1 approval".to_owned()),
            n => asked.push(format!("{n} approvals")),
        }
        match asking.questions {
            0 => {}
            1 => asked.push("1 question".to_owned()),
            n => asked.push(format!("{n} questions")),
        }
        let words = |words: &str| Said::Words(words.to_owned());
        let (standing, said) = match (&row.site, &summary.turn) {
            _ if !asked.is_empty() => (Standing::NeedsYou, Said::Words(asked.join(", "))),
            (Site::Deleted(_), _) => (Standing::Idle, words("Read only")),
            (Site::Machine { .. } | Site::Client { .. }, _) if away.is_some() => {
                let host = host_name(&row.site);
                let said = match away {
                    Some(Away::Revoked) => format!("{host} was revoked"),
                    _ => format!("Waiting for {host}"),
                };
                (Standing::Waiting, Said::Words(said))
            }
            (_, RootTurn::Working { since }) => {
                (Standing::Working, Said::Working { since: *since })
            }
            (_, RootTurn::Stopped(failure)) => {
                (Standing::stopped(failure), words(words::stopped(failure)))
            }
            (_, RootTurn::Idle) => (Standing::Idle, words("Idle")),
        };
        Self {
            standing,
            said,
            place: Shelter::of(&row.site),
            last: summary.last_millis,
        }
    }

    /// What its state says at `now` (epoch milliseconds).
    pub fn words(&self, now: i64) -> String {
        match &self.said {
            Said::Words(said) => said.clone(),
            Said::Working { since } => format!("Working {}", words::duration(now - since)),
        }
    }

    /// When it was last active, as said at `now`.
    pub fn when(&self, now: i64) -> String {
        words::ago(now, self.last)
    }

    /// When it was last active, as said at `now` in a narrow list's column.
    pub fn short(&self, now: i64) -> String {
        words::ago_short(now, self.last)
    }
}

/// The name a session's host goes by where it is waited for.
fn host_name(site: &Site) -> &str {
    match site {
        Site::Machine {
            name: Some(name), ..
        }
        | Site::Client { name, .. } => name,
        _ => "its machine",
    }
}

/// A session's line in a list: what it is called, its product by name and badge, and how
/// it stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub detail: Detail,
    pub title: String,
    pub product: String,
    pub badge: Option<Badge>,
    pub shown: Shown,
    /// The start of its root's newest answer as words, where its product is presented as a
    /// chat and the start has words, not code alone.
    pub reply: Option<String>,
}

impl Line {
    /// `row`'s line, its product as `offered` names it, where the hosts in `away` cannot
    /// run it now. A session not yet titled is untitled; a product not offered goes by
    /// its own name, with no badge.
    pub fn of(row: &SessionRow, offered: &[Offered], away: &BTreeMap<HostId, Away>) -> Self {
        let profile = (offered.iter())
            .map(|offered| &offered.profile)
            .find(|profile| profile.host == row.product);
        let title = row.summary.title.as_ref().map(|title| title.text.clone());
        let waits = row.site.host().and_then(|host| away.get(&host).copied());
        let presentation = profile.map_or(Presentation::Workbench, |profile| profile.presentation);
        let detail = Detail {
            id: row.id,
            presentation,
        };
        let (badge, reply) = match presentation {
            Presentation::Workbench => (profile.and_then(|profile| profile.badge.clone()), None),
            Presentation::Chat => (
                None,
                (row.summary.reply.as_ref())
                    .map(|reply| said(reply.as_str()))
                    .filter(|said| !said.trim().is_empty()),
            ),
        };
        Self {
            detail,
            title: title.unwrap_or_else(|| detail.collection().untitled()),
            product: profile.map_or_else(
                || row.product.to_string(),
                |profile| profile.display_name.to_string(),
            ),
            badge,
            shown: Shown::of(row, waits),
            reply,
        }
    }

    /// What a phone's row says under its title in place of its state: a chat's answer
    /// while it stands idle.
    pub fn answer(&self) -> Option<&str> {
        let idle = self.shown.standing == Standing::Idle;
        self.reply.as_deref().filter(|_| idle)
    }
}

/// The words Markdown `text` reads as, its code left out.
fn said(text: &str) -> String {
    let mut words = String::new();
    for block in markdown::nodes(text, markdown::untrusted, |_| None) {
        markdown::words(&block, &mut words);
    }
    words
}

/// A host's directory and its sessions there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace<T> {
    pub path: String,
    pub rows: Vec<T>,
}

/// The sessions of `rows` on `host`, by the directory each works in: the directory last
/// active first, and within one the session last active first. Ties keep the order in
/// which directories and sessions first appear.
pub fn workspaces(rows: &[SessionRow], host: HostId) -> Vec<Workspace<&SessionRow>> {
    let mut held: IndexMap<&str, Vec<&SessionRow>> = IndexMap::new();
    for row in rows.iter().filter(|row| row.site.host() == Some(host)) {
        let path = match &row.site {
            Site::Machine { workspace, .. } => workspace.as_str(),
            Site::Client { workspace, .. } => workspace.as_str(),
            _ => continue,
        };
        held.entry(path).or_default().push(row);
    }
    let mut workspaces: Vec<_> = held
        .into_iter()
        .map(|(path, mut rows)| {
            rows.sort_by_key(|row| Reverse(row.summary.last_millis));
            Workspace {
                path: path.to_owned(),
                rows,
            }
        })
        .collect();
    workspaces.sort_by_key(|workspace| Reverse(workspace.rows[0].summary.last_millis));
    workspaces
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use skyhook_base::path::TargetPath;
    use skyhook_display::identity::SessionId;
    use skyhook_display::product::{BadgeTone, Presentation, Profile, RootMode, Rooting};
    use skyhook_display::session::{Asking, Failure, SessionSummary, SessionTitle, TitleSource};
    use skyhook_display::tool::policy::Requires;
    use skyhook_display::{Held, MachineId, PlaceKind, Uprooted};

    const MINUTE: i64 = 60_000;
    const NOW: i64 = 100 * 24 * 60 * MINUTE;

    pub(crate) fn row(id: u8, site: Site, turn: RootTurn, asking: Asking) -> SessionRow {
        SessionRow {
            id: SessionId::from_bytes([id; 16]),
            product: "skyhook".parse().unwrap(),
            site,
            summary: SessionSummary {
                title: None,
                last_millis: NOW - 3 * MINUTE,
                entries: 1,
                mode: None,
                turn,
                asking,
                reply: None,
            },
            held: Held::Free,
        }
    }

    fn machine(name: Option<&str>) -> Site {
        on(1, name, "~/infra")
    }

    fn on(machine: i64, name: Option<&str>, workspace: &str) -> Site {
        Site::Machine {
            machine: MachineId(machine),
            name: name.map(str::to_owned),
            workspace: TargetPath::new(workspace),
        }
    }

    /// What a row asks names its standing before anything else; then a deleted host, an
    /// offline one, by its name or as its machine where it has none, a revoked one, a
    /// working turn with how long it has worked at the time it is said, a failed one, one
    /// interrupted or cancelled, and idle.
    #[test]
    fn a_row_says_what_it_asks_first_then_its_host_then_its_turn() {
        let working = RootTurn::Working {
            since: NOW - 72 * MINUTE,
        };
        let asking = |approvals, questions| Asking {
            approvals,
            questions,
        };
        let none = asking(0, 0);
        let shown = |site, turn, asking, offline: bool| {
            let away = offline.then_some(Away::Offline);
            let shown = Shown::of(&row(1, site, turn, asking), away);
            (shown.standing, shown.words(NOW))
        };
        let build = || machine(Some("build-1"));
        let cases = [
            (
                shown(build(), working.clone(), asking(1, 0), true),
                (Standing::NeedsYou, "1 approval"),
            ),
            (
                shown(build(), RootTurn::Idle, asking(2, 3), false),
                (Standing::NeedsYou, "2 approvals, 3 questions"),
            ),
            (
                shown(build(), RootTurn::Idle, asking(0, 1), false),
                (Standing::NeedsYou, "1 question"),
            ),
            (
                shown(
                    Site::Deleted(Uprooted::Machine),
                    working.clone(),
                    none,
                    true,
                ),
                (Standing::Idle, "Read only"),
            ),
            (
                shown(
                    Site::Deleted(Uprooted::Machine),
                    RootTurn::Idle,
                    asking(0, 1),
                    false,
                ),
                (Standing::NeedsYou, "1 question"),
            ),
            (
                shown(build(), working.clone(), none, true),
                (Standing::Waiting, "Waiting for build-1"),
            ),
            (
                {
                    let revoked = row(1, build(), working.clone(), none);
                    let shown = Shown::of(&revoked, Some(Away::Revoked));
                    (shown.standing, shown.words(NOW))
                },
                (Standing::Waiting, "build-1 was revoked"),
            ),
            (
                shown(machine(None), working.clone(), none, true),
                (Standing::Waiting, "Waiting for its machine"),
            ),
            (
                shown(build(), working.clone(), none, false),
                (Standing::Working, "Working 1h 12m 00s"),
            ),
            (
                shown(
                    Site::Scratch,
                    RootTurn::Stopped(TurnFailure::Failed(Failure::OutputLimit)),
                    none,
                    false,
                ),
                (Standing::Failed, "Turn failed"),
            ),
            (
                shown(
                    Site::Scratch,
                    RootTurn::Stopped(TurnFailure::Interrupted),
                    none,
                    false,
                ),
                (Standing::Stopped, "Interrupted"),
            ),
            (
                shown(
                    Site::Scratch,
                    RootTurn::Stopped(TurnFailure::Cancelled),
                    none,
                    false,
                ),
                (Standing::Stopped, "Cancelled"),
            ),
            (
                shown(Site::Scratch, RootTurn::Idle, none, false),
                (Standing::Idle, "Idle"),
            ),
        ];
        for ((standing, words), (want, said)) in cases {
            assert_eq!((standing, words.as_str()), (want, said));
        }
    }

    /// A line names its session by its title, or as untitled; its product as offered,
    /// with the product's own badge, or by the product's name where it is not offered;
    /// and it waits only where its own host is offline; an idle chat's answer, as words, is
    /// its line on a phone, and nothing else's is, nor an answer that opens with code alone.
    #[test]
    fn a_line_names_its_session_and_product_and_waits_for_its_own_host() {
        let profile = Profile {
            host: "skyhook".parse().unwrap(),
            display_name: "Skyhook Security".into(),
            root_mode: RootMode::Switchable,
            rooting: Rooting::Workspace,
            capabilities: Vec::new(),
            required: Requires::none(),
            badge: Some(Badge {
                label: "SEC".into(),
                tone: BadgeTone::Pink,
            }),
            presentation: Presentation::Workbench,
            delegation: None,
        };
        let offered = [Offered {
            profile,
            place: PlaceKind::Machine,
        }];
        let mut titled = row(1, on(1, Some("a"), "/w"), RootTurn::Idle, Asking::default());
        titled.summary.title = Some(SessionTitle {
            text: "Fix it".to_owned(),
            source: TitleSource::User,
        });
        let offline = BTreeMap::from([(HostId::Machine(MachineId(2)), Away::Offline)]);
        let line = Line::of(&titled, &offered, &offline);
        let said = (
            line.title.as_str(),
            line.product.as_str(),
            line.badge.is_some(),
        );
        assert_eq!(said, ("Fix it", "Skyhook Security", true));
        assert_eq!(line.shown.standing, Standing::Idle);
        let elsewhere = row(2, on(2, Some("b"), "/w"), RootTurn::Idle, Asking::default());
        let line = Line::of(&elsewhere, &[], &offline);
        let said = (line.title.as_str(), line.product.as_str(), line.badge);
        assert_eq!(said, ("Untitled session", "skyhook", None));
        assert_eq!(line.shown.standing, Standing::Waiting);
        let chat = [Offered {
            profile: Profile {
                presentation: Presentation::Chat,
                ..offered[0].profile.clone()
            },
            ..offered[0].clone()
        }];
        let answered = |turn| {
            let mut answered = row(3, Site::Scratch, turn, Asking::default());
            answered.summary.reply = Some("## It is a *list*".parse().unwrap());
            answered
        };
        let idle = Line::of(&answered(RootTurn::Idle), &chat, &offline);
        assert_eq!(
            (idle.answer(), idle.badge.as_ref()),
            (Some("It is a list"), None)
        );
        let working = Line::of(&answered(RootTurn::Working { since: 0 }), &chat, &offline);
        assert_eq!(working.answer(), None);
        let mut code = answered(RootTurn::Idle);
        code.summary.reply = Some("```rust".parse().unwrap());
        assert_eq!(Line::of(&code, &chat, &offline).answer(), None);
        let workbench = Line::of(&answered(RootTurn::Idle), &offered, &offline);
        assert_eq!(workbench.answer(), None);
    }

    /// A host's sessions go by their directories, the directory last active first and
    /// each directory's newest first, and no other host's are among them.
    #[test]
    fn a_hosts_sessions_go_by_their_directories_newest_first() {
        let session = |id, site, last| {
            let mut row = row(id, site, RootTurn::Idle, Asking::default());
            row.summary.last_millis = last;
            row
        };
        let rows = [
            session(1, on(1, None, "/b"), 20),
            session(2, on(1, None, "/z"), 10),
            session(3, on(1, None, "/a"), 30),
            session(5, on(1, None, "/z"), 30),
            session(4, on(1, None, "/z"), 30),
            session(6, on(2, None, "/a"), 99),
            session(7, Site::Scratch, 99),
        ];
        let grouped = workspaces(&rows, HostId::Machine(MachineId(1)));
        let shown: Vec<_> = (grouped.iter())
            .map(|workspace| {
                let ids = workspace.rows.iter().map(|row| row.id.to_bytes()[0]);
                (workspace.path.as_str(), ids.collect::<Vec<_>>())
            })
            .collect();
        assert_eq!(
            shown,
            [("/z", vec![5, 4, 2]), ("/a", vec![3]), ("/b", vec![1])]
        );
    }
}
