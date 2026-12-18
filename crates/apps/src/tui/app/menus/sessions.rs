//! Switching between the open sessions and the workspace's saved ones.
use super::{Emphasis, Item, MenuKind, MenuLoaded};
use crate::text::brief;
use crate::tui::app::{App, Peer, PeerSession, SlotKey, TITLE_CHARS, Work};
use crate::tui::format::Clock;
use crate::tui::model::AgentDisplayState;
use skyhook::display::Sessions;
use skyhook_display::identity::SessionId;
use skyhook_display::session::RootTurn;
use skyhook_display::words::ago;
use skyhook_display::{Held, List, OnHost, SessionList, SessionRow};
use tokio_util::task::AbortOnDropHandle;

/// A switch-session row: an open session by host key, or one saved on disk.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SessionRef {
    Live(SlotKey),
    Saved(SessionId, SavedStatus),
}

/// A saved session as the switcher shows it before opening it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavedStatus {
    /// Held open when the list was read, by another Skyhook instance or by a
    /// session still closing here; only a hint, as opening decides.
    Locked,
    /// Its root agent's state, as its journaled turns leave it.
    Closed(AgentDisplayState),
    /// Its state could not be read; it draws no glyph.
    Unknown,
}

/// How recently a row's session was active; a draft is as new as it gets.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Recency {
    At(i64),
    Now,
}

/// Which group a row sorts into, last first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    /// Viewed, unstarted and saved sessions.
    Rest,
    Activated,
    Current,
}

impl SavedStatus {
    fn of(row: &SessionRow) -> Self {
        match row.held {
            Held::Here | Held::Elsewhere => Self::Locked,
            // One free here is open nowhere, so it is never working.
            Held::Free => Self::Closed(match &row.summary.turn {
                RootTurn::Stopped(failure) => AgentDisplayState::stopped(failure),
                RootTurn::Idle | RootTurn::Working { .. } => AgentDisplayState::Ready,
            }),
            Held::Unknown => Self::Unknown,
        }
    }
}

fn saved_row(row: &SessionRow, time: String) -> (String, Vec<String>) {
    let summary = &row.summary;
    let id = row.id.to_string();
    let label = summary
        .title
        .as_ref()
        .map_or_else(|| id.clone(), |title| brief(&title.text, TITLE_CHARS));
    let events = format!("{} events", summary.entries);
    let mode = summary
        .mode
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    (label, vec![id, events, mode, time])
}

/// Hand `show` the saved sessions' rows it holds, newest first, as it first holds them and
/// again as each push changes them, until they are no longer followed; a subscription
/// refused is handed as its refusal. Each row stays as last shown once they are not.
async fn follow_sessions(
    (sessions, host): (Sessions, Option<OnHost>),
    show: impl Fn(Result<&SessionList, String>),
) {
    let mut query = List::newest().query.uncounted();
    query.filter.host = host;
    let (page, mut subscription) = match sessions.subscribe_list(query.clone()).await {
        Ok(subscribed) => subscribed,
        Err(refused) => return show(Err(refused.to_string())),
    };
    let mut list = SessionList::of(&query, page);
    loop {
        show(Ok(&list));
        let Ok(push) = subscription.recv().await else {
            return;
        };
        list.apply(push);
    }
}

/// The current session first, then the other activated sessions, working ones
/// first, then every other open or saved session, each group newest first.
/// Activated rows are emphasized. Each row's columns, right to left by importance: how long
/// before `now` it was last active, its mode, how many events it holds, and its id.
fn session_rows(list: &[SessionRow], peers: &[Peer], now: i64) -> Vec<Item<SessionRef>> {
    // Take each open session once without disturbing the list order for ties.
    let mut saved: indexmap::IndexMap<_, _> = list.iter().map(|row| (row.id, Some(row))).collect();
    let mut take = |id| saved.get_mut(&id).and_then(Option::take);
    let time = |last| ago(now, last);
    let mut rows: Vec<_> = peers
        .iter()
        .map(|peer| {
            let draft = || {
                let columns = ["", "", "", "draft"].map(String::from);
                ("New session".to_owned(), columns.into(), Recency::Now)
            };
            let (label, columns, recency) = match peer.session {
                PeerSession::Draft => draft(),
                // It reads as a draft until its first record is observed.
                PeerSession::Started { id, .. } => {
                    take(id);
                    draft()
                }
                PeerSession::Open { id, last, .. } => {
                    let (label, columns) = match take(id) {
                        Some(row) => saved_row(row, time(last)),
                        None => {
                            let columns =
                                [id.to_string(), String::new(), String::new(), time(last)];
                            ("New session".to_owned(), columns.into())
                        }
                    };
                    (label, columns, Recency::At(last))
                }
            };
            let activated = peer.session.activated();
            let emphasis = if activated {
                Emphasis::Strong
            } else {
                Emphasis::Normal
            };
            let item = Item::columned(SessionRef::Live(peer.key), label, "", columns);
            let group = match (peer.current, activated) {
                (true, _) => Group::Current,
                (false, true) => Group::Activated,
                (false, false) => Group::Rest,
            };
            ((group, peer.working, recency), item.emphasized(emphasis))
        })
        .collect();
    rows.extend(saved.into_values().flatten().map(|row| {
        let value = SessionRef::Saved(row.id, SavedStatus::of(row));
        let last = row.summary.last_millis;
        let (label, columns) = saved_row(row, time(last));
        let item = Item::columned(value, label, "", columns);
        ((Group::Rest, false, Recency::At(last)), item)
    }));
    rows.sort_by_key(|(order, _)| std::cmp::Reverse(*order));
    rows.into_iter().map(|(_, item)| item).collect()
}

impl App {
    pub(in crate::tui::app) fn open_sessions(&mut self) {
        // Attached to a machine, the server lists its sessions there: the terminal's are
        // those of its directory.
        let listed = self.drafts.rooting.listed(&self.workspace);
        let sessions = (self.sessions.clone(), listed);
        let peers = self.peers.clone();
        let tx = self.tx.clone();
        self.open("Switch session", MenuKind::Sessions(vec![]));
        let menu = self.menu.as_mut().unwrap();
        let id = menu.id;
        let following = follow_sessions(sessions, move |list| {
            let rows = list.map(|list| session_rows(list.rows(), &peers, Clock::now().millis()));
            let _ = tx.send(Work::MenuLoaded(MenuLoaded::Sessions(id, rows)));
        });
        menu.following = Some(AbortOnDropHandle::new(tokio::spawn(following)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The current session leads even while only viewed, then the other
    /// activated sessions, working first, then viewed, unstarted and saved ones,
    /// each group newest first; activated rows are bold.
    #[test]
    fn switch_menu_pins_current_then_activated_sessions_then_orders_by_last_activity() {
        use crate::tui::app::session::Activation::{Activated, Viewed};
        use skyhook_display::job::JobState;
        use skyhook_display::session::{RootTurn, SessionSummary, TurnFailure};
        let ids: Vec<_> = (0..8).map(|_| SessionId::generate().unwrap()).collect();
        // One saved session stopped with its prompt unanswered, and another instance
        // holds one.
        let listed = |index: usize, last_millis| {
            let summary = SessionSummary {
                title: None,
                last_millis,
                entries: 0,
                mode: None,
                turn: match index {
                    3 => RootTurn::Stopped(TurnFailure::Interrupted),
                    _ => RootTurn::Idle,
                },
                asking: Default::default(),
                reply: None,
            };
            let held = match index {
                4 => Held::Elsewhere,
                _ => Held::Free,
            };
            SessionRow {
                id: ids[index],
                product: "skyhook".parse().unwrap(),
                site: skyhook_display::Site::Own,
                summary,
                held,
            }
        };
        let last = [5, 6, 20, 40, 30, 7, 8, 9].into_iter().enumerate();
        let saved: Vec<_> = last.map(|(index, last)| listed(index, last)).collect();
        let keys: Vec<_> = std::iter::successors(Some(SlotKey::default()), |key| Some(key.next()))
            .take(6)
            .collect();
        let peer = |key, session, working| Peer {
            key,
            session,
            current: key == keys[0],
            state: AgentDisplayState::Ready,
            attention: false,
            working,
        };
        let open = |id, last, activation| PeerSession::Open {
            id,
            last,
            activation,
        };
        // The current session is viewed, idle and oldest; an activated session is
        // older than every viewed and saved one; an unstarted draft is not
        // activated, one whose journal exists is. Open sessions are never
        // listed again as saved.
        let peers = vec![
            peer(keys[0], open(ids[0], 1, Viewed), false),
            peer(keys[1], open(ids[1], 0, Activated), true),
            peer(keys[2], PeerSession::Draft, false),
            peer(
                keys[3],
                PeerSession::Started {
                    id: ids[5],
                    activation: Activated,
                },
                false,
            ),
            peer(keys[4], open(ids[6], 2, Activated), false),
            peer(keys[5], open(ids[7], 50, Viewed), false),
        ];
        let now = 60_000;
        let items = session_rows(&saved, &peers, now);
        let rows: Vec<_> = items.iter().map(|item| item.value).collect();
        let live = [keys[0], keys[1], keys[3], keys[4], keys[2], keys[5]].map(SessionRef::Live);
        assert_eq!(rows.len(), 9);
        assert!(rows[..6] == live);
        let saved = [
            SessionRef::Saved(
                ids[3],
                SavedStatus::Closed(AgentDisplayState::Job(JobState::Interrupted)),
            ),
            SessionRef::Saved(ids[4], SavedStatus::Locked),
            SessionRef::Saved(ids[2], SavedStatus::Closed(AgentDisplayState::Ready)),
        ];
        assert!(rows[6..] == saved);
        let emphasis: Vec<_> = items.iter().map(|item| item.emphasis).collect();
        let (normal, strong) = (Emphasis::Normal, Emphasis::Strong);
        let expected = [
            normal, strong, strong, strong, normal, normal, normal, normal, normal,
        ];
        assert_eq!(emphasis, expected);
        let time = |index: usize| items[index].columns[3].as_str();
        assert_eq!(time(0), ago(now, 1));
        assert_eq!(items[0].columns[0], ids[0].to_string());
        assert!(time(2) == "draft" && time(4) == "draft");

        // A push can move a saved row and change its glyph without changing the selection.
        let mut menu =
            super::super::Menu::new(Default::default(), String::new(), MenuKind::Sessions(items));
        menu.select(7);
        let mut unlocked = listed(4, 90);
        unlocked.held = Held::Free;
        menu.replace_items(MenuKind::Sessions(session_rows(&[unlocked], &peers, now)));
        assert_eq!(menu.selected(), 5);

        // Once activated, the current session is bold too.
        let mut peers = peers;
        peers[0].session = open(ids[0], 1, Activated);
        let items = session_rows(&[], &peers, now);
        assert!(items[0].value == live[0] && items[0].emphasis == strong);
    }
}
