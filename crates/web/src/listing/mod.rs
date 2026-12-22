//! What a front end shows of the rows it lists: a session's line (its title, its product,
//! its state in words, where it runs and when it was last active), a host's row, and a
//! host's sessions by the directory they work in, and which changes of a row a person is
//! told of. One vocabulary, which every list of
//! sessions and every host's view draws from. What depends on the time is said at the
//! time it is drawn, so a line changes only as its session or its host does.
mod collection;
pub mod dock;
pub mod host;
pub mod load;
pub mod moment;

pub use collection::{CHATS, Collection, Compose, CreateLink, Detail, SESSIONS};
pub use skyhook_display::SavedWorkspace as Saved;

use std::collections::BTreeMap;

use skyhook_display::product::{Badge, Presentation};

use crate::{markdown, workbench::counted};
use skyhook_display::job::JobState;
use skyhook_display::session::{ReplyLine, RootTurn, TurnFailure};
use skyhook_display::words;
use skyhook_display::{
    FilterCounts, HostId, ListQuery, Offered, SessionRow, Shelter, Site, StateGroup,
};

/// Wait for typed search text, not a sort or filter change. Before the first
/// character History has no remote list at all.
pub fn search_delay_ms(before: Option<&ListQuery>, next: &ListQuery) -> i32 {
    let previous = before.and_then(|list| list.search.as_ref());
    if next.search.is_some() && next.search.as_ref() != previous {
        250
    } else {
        0
    }
}

/// One History screen's rows and counts change together. Until the current
/// query answers, its last page is for display only.
#[derive(Default, PartialEq, Eq)]
pub struct History {
    pub lines: Vec<Line>,
    pub counts: Option<FilterCounts>,
    pub pending: bool,
}

impl History {
    pub fn show(previous: Option<Self>, answer: Option<(Vec<Line>, FilterCounts)>) -> (Self, bool) {
        if let Some((lines, counts)) = answer {
            let next = Self {
                lines,
                counts: Some(counts),
                pending: false,
            };
            let changed = previous.as_ref() != Some(&next);
            return (next, changed);
        }
        let mut held = previous.unwrap_or_default();
        let changed = !held.pending;
        held.pending = true;
        (held, changed)
    }

    pub fn selectable(&self) -> &[Line] {
        if self.pending { &[] } else { &self.lines }
    }
}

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
        let words = |words: &str| Said::Words(words.to_owned());
        let (standing, said) = match (&row.site, &summary.turn) {
            _ if StateGroup::of(summary) == StateGroup::NeedsYou => {
                let asking = summary.asking;
                let mut asked = Vec::new();
                if asking.approvals > 0 {
                    asked.push(counted(asking.approvals.into(), "approval", "approvals"));
                }
                if asking.questions > 0 {
                    asked.push(counted(asking.questions.into(), "question", "questions"));
                }
                (Standing::NeedsYou, Said::Words(asked.join(", ")))
            }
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
    reply: Option<ReplyLine>,
}

impl Line {
    /// `row`'s line, its product as `offered` names it, where the hosts in `away` cannot
    /// run it now. A session not yet titled is untitled; a product not offered goes by
    /// its own name, with no badge.
    pub fn of(row: &SessionRow, offered: &[Offered], away: &BTreeMap<HostId, Away>) -> Self {
        let profile = (offered.iter())
            .map(|offered| &offered.profile)
            .find(|profile| profile.host == row.product);
        let title = row
            .summary
            .title
            .as_ref()
            .map(|title| title.text.to_string());
        let waits = row.site.host().and_then(|host| away.get(&host).copied());
        let presentation = profile.map_or(Presentation::Workbench, |profile| profile.presentation);
        let detail = Detail {
            id: row.id,
            presentation,
        };
        let badge = match presentation {
            Presentation::Workbench => profile.and_then(|profile| profile.badge.clone()),
            Presentation::Chat => None,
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
            reply: None,
        }
    }

    /// Only visible History rows consume answer previews. Navigation uses plain lines.
    pub fn history(row: &SessionRow, offered: &[Offered], away: &BTreeMap<HostId, Away>) -> Self {
        let mut line = Self::of(row, offered, away);
        if line.detail.presentation == Presentation::Chat && line.shown.standing == Standing::Idle {
            line.reply.clone_from(&row.summary.reply);
        }
        line
    }

    /// Read Markdown only when drawing the keyed row, not on every inventory update.
    pub fn answer(&self) -> Option<String> {
        let text = self.reply.as_ref()?.as_str();
        let mut words = String::new();
        for block in markdown::nodes(text, markdown::untrusted, |_| None) {
            markdown::words(&block, &mut words);
        }
        (!words.trim().is_empty()).then_some(words)
    }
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

    #[test]
    fn history_waits_for_the_first_character_and_each_text_change_only() {
        use skyhook_display::{Groups, Order, PageRows};

        let all = ListQuery::first(Order::NEWEST, PageRows::EVERY);
        let first = ListQuery {
            search: Some("r".parse().unwrap()),
            ..all.clone()
        };
        let next = ListQuery {
            search: Some("re".parse().unwrap()),
            ..all.clone()
        };
        let mut filtered = next.clone();
        filtered.filter.groups = Groups::only(StateGroup::Idle);
        assert_eq!(search_delay_ms(None, &first), 250);
        assert_eq!(search_delay_ms(Some(&first), &next), 250);
        assert_eq!(search_delay_ms(Some(&next), &filtered), 0);
        assert_eq!(search_delay_ms(Some(&next), &all), 0);
    }

    #[test]
    fn history_keeps_the_last_page_and_counts_until_the_search_answers() {
        let line = |id| {
            Line::history(
                &row(id, Site::Scratch, RootTurn::Idle, Asking::default()),
                &[],
                &BTreeMap::new(),
            )
        };
        let counts = |idle| FilterCounts {
            idle,
            ..FilterCounts::default()
        };
        let (all, _) = History::show(None, Some((vec![line(1), line(2)], counts(3))));
        let (waiting, _) = History::show(Some(all), None);
        assert!(waiting.selectable().is_empty());
        assert_eq!(waiting.lines, [line(1), line(2)]);
        assert_eq!(waiting.counts, Some(counts(3)));
        let (first, _) = History::show(Some(waiting), Some((vec![line(2)], counts(1))));
        assert_eq!(first.selectable(), [line(2)]);
        let (waiting, _) = History::show(Some(first), None);
        assert!(waiting.selectable().is_empty());
        assert_eq!(waiting.lines, [line(2)]);
        assert_eq!(waiting.counts, Some(counts(1)));
        let (empty, _) = History::show(Some(waiting), Some((vec![], counts(0))));
        assert!(!empty.pending);
        assert!(empty.lines.is_empty());
        assert_eq!(empty.counts, Some(counts(0)));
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
        let offline = Some(Away::Offline);
        let shown = |site, turn, asking, away| {
            let shown = Shown::of(&row(1, site, turn, asking), away);
            (shown.standing, shown.words(NOW))
        };
        let build = || machine(Some("build-1"));
        let cases = [
            (
                shown(build(), working.clone(), asking(1, 0), offline),
                (Standing::NeedsYou, "1 approval"),
            ),
            (
                shown(build(), RootTurn::Idle, asking(2, 3), None),
                (Standing::NeedsYou, "2 approvals, 3 questions"),
            ),
            (
                shown(
                    Site::Deleted(Uprooted::Machine),
                    working.clone(),
                    none,
                    offline,
                ),
                (Standing::Idle, "Read only"),
            ),
            (
                shown(
                    Site::Deleted(Uprooted::Machine),
                    RootTurn::Idle,
                    asking(0, 1),
                    None,
                ),
                (Standing::NeedsYou, "1 question"),
            ),
            (
                shown(build(), working.clone(), none, offline),
                (Standing::Waiting, "Waiting for build-1"),
            ),
            (
                shown(build(), working.clone(), none, Some(Away::Revoked)),
                (Standing::Waiting, "build-1 was revoked"),
            ),
            (
                shown(machine(None), working.clone(), none, offline),
                (Standing::Waiting, "Waiting for its machine"),
            ),
            (
                shown(build(), working.clone(), none, None),
                (Standing::Working, "Working 1h 12m 00s"),
            ),
            (
                shown(
                    Site::Scratch,
                    RootTurn::Stopped(TurnFailure::Failed(Failure::OutputLimit)),
                    none,
                    None,
                ),
                (Standing::Failed, "Turn failed"),
            ),
            (
                shown(
                    Site::Scratch,
                    RootTurn::Stopped(TurnFailure::Interrupted),
                    none,
                    None,
                ),
                (Standing::Stopped, "Interrupted"),
            ),
            (
                shown(
                    Site::Scratch,
                    RootTurn::Stopped(TurnFailure::Cancelled),
                    none,
                    None,
                ),
                (Standing::Stopped, "Cancelled"),
            ),
            (
                shown(Site::Scratch, RootTurn::Idle, none, None),
                (Standing::Idle, "Idle"),
            ),
        ];
        for ((standing, words), (want, said)) in cases {
            assert_eq!((standing, words.as_str()), (want, said));
        }
    }

    pub(crate) fn product() -> Offered {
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
        Offered {
            profile,
            place: PlaceKind::Machine,
        }
    }

    /// A line names its session by its title, or as untitled; its product as offered,
    /// with the product's own badge, or by the product's name where it is not offered;
    /// and it waits only where its own host is offline; an idle chat's answer, as words, is
    /// its preview in History, and nothing else's is, nor an answer that opens with code alone.
    #[test]
    fn a_line_names_its_session_and_product_and_waits_for_its_own_host() {
        let offered = [product()];
        let mut titled = row(1, on(1, Some("a"), "/w"), RootTurn::Idle, Asking::default());
        titled.summary.title = Some(SessionTitle {
            text: "Fix it".into(),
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
        let mut chat = [product()];
        chat[0].profile.presentation = Presentation::Chat;
        let answered = |turn| {
            let mut answered = row(3, Site::Scratch, turn, Asking::default());
            answered.summary.reply = Some("## It is a *list*".parse().unwrap());
            answered
        };
        let idle = Line::history(&answered(RootTurn::Idle), &chat, &offline);
        assert_eq!(
            (idle.answer().as_deref(), idle.badge.as_ref()),
            (Some("It is a list"), None)
        );
        let working = Line::history(&answered(RootTurn::Working { since: 0 }), &chat, &offline);
        assert_eq!(working.answer(), None);
        let mut code = answered(RootTurn::Idle);
        code.summary.reply = Some("```rust".parse().unwrap());
        assert_eq!(Line::history(&code, &chat, &offline).answer(), None);
        let workbench = Line::history(&answered(RootTurn::Idle), &offered, &offline);
        assert_eq!(workbench.answer(), None);
    }

    /// A host's sessions go by their directories, the directory last active first and
    /// each directory's newest first, and no other host's are among them.
    #[test]
    fn a_hosts_sessions_go_by_their_directories_newest_first() {
        let session = |id, site| row(id, site, RootTurn::Idle, Asking::default());
        let rows = [
            session(6, on(2, None, "/a")),
            session(7, Site::Scratch),
            session(5, on(1, None, "/z")),
            session(3, on(1, None, "/a")),
            session(4, on(1, None, "/z")),
            session(1, on(1, None, "/b")),
            session(2, on(1, None, "/z")),
        ];
        let saved = |machine, path: &str, title: &str| Saved {
            host: HostId::Machine(MachineId(machine)),
            path: path.into(),
            title: Some(title.into()),
        };
        let catalog = [
            saved(1, "/a", "Current"),
            saved(1, "/another", "Next"),
            saved(1, "/empty", "Last"),
            saved(2, "/a", "Elsewhere"),
            saved(2, "/other", "Other"),
        ];
        let dock = dock::Dock::of(&rows, &[]);
        let areas = dock.areas(&catalog);
        let shown: Vec<_> = areas
            .on(&dock, HostId::Machine(MachineId(1)))
            .map(|(area, _, group)| {
                let ids = group
                    .rows(&rows)
                    .map(|row| row.id.to_bytes()[0])
                    .collect::<Vec<_>>();
                (areas.workspace(area).unwrap().label(), ids)
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("z".to_owned(), vec![5, 4, 2]),
                ("Current".to_owned(), vec![3]),
                ("b".to_owned(), vec![1]),
                ("Next".to_owned(), vec![]),
                ("Last".to_owned(), vec![])
            ]
        );

        let active = dock::Area::from(&catalog[0]);
        let empty = dock::Area::from(&catalog[1]);
        assert_eq!(dock.group(&empty).counts.all(), 0);
        let renamed = dock.areas(&[saved(1, "/a", "Renamed")]);
        let places = renamed.places(&dock, &BTreeMap::new(), &dock::Launches::default());
        assert_eq!(places[&active].label, "Renamed");
        assert_eq!(places[&active].back.unwrap().id, rows[3].id);
        assert!(!places.contains_key(&empty));
        assert_eq!(dock.areas(&[]).workspace(&active).unwrap().label(), "a");
    }
}
