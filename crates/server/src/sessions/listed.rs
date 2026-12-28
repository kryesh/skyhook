//! Persist what open sessions tell the host off the session loop. Each turn writes the
//! latest row and first prompt per session and all accepted selections in order. Only
//! committed changes reach account subscribers.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use skyhook::{
    db::{Db, DbError, DbResult, preferences},
    session::SessionStore,
};
use skyhook_display::{
    Held, RowChange,
    identity::SessionId,
    session::{FirstPrompt, SessionSummary},
};

use super::index;
use crate::{
    Server,
    account::AccountId,
    notices::{Listing as Audience, Saved},
};

/// What the sessions told that is not yet written, and whether a task is writing it.
#[derive(Default)]
pub(crate) struct Listing {
    told: HashMap<(AccountId, SessionId), Told>,
    // Unlike rows, selections across sessions must retain acceptance order.
    selections: Vec<(AccountId, Saved)>,
    writing: bool,
}

/// What one session told that waits to be written.
#[derive(Clone, Default)]
struct Told {
    row: Option<(SessionSummary, Option<Held>)>,
    prompt: Option<Arc<FirstPrompt>>,
}

impl Told {
    /// The report changes neither ownership, visibility nor site. The saved row and
    /// the report therefore give both sides without a second joined lookup.
    fn write(
        &self,
        db: &Db,
        key: (AccountId, SessionId),
        audience: Option<Audience>,
    ) -> DbResult<Option<RowChange>> {
        // A new prompt alone also tells ordinary lists, unless already indexed.
        let read = match audience {
            Some(_) if self.prompt.is_some() => Some(Audience::Search),
            _ => audience,
        };
        let was = index::watched(db, key, read)?;
        if let Some((row, held)) = &self.row {
            index::write(db, key, row, *held)?;
        }
        let prompt = match &self.prompt {
            Some(prompt) => Some(index::prompted(db, key.0, key.1, prompt)?),
            None => None,
        };
        let Some(mut was) = was else {
            return Ok(None);
        };
        let row = match &self.row {
            Some((summary, held)) if index::reads_back(summary) => {
                // A prompt title can fill a whole message. Keep one copy across
                // queued changes, not another database copy for every old row.
                if was.row.summary.title == summary.title {
                    was.row.summary.title.clone_from(&summary.title);
                }
                skyhook_display::SessionRow {
                    summary: summary.clone(),
                    held: held.unwrap_or(Held::Free),
                    id: was.row.id,
                    product: was.row.product.clone(),
                    site: was.row.site.clone(),
                }
            }
            Some(_) => {
                return Ok(RowChange::between(
                    Some(was),
                    index::watched(db, key, read)?,
                ));
            }
            None => was.row.clone(),
        };
        let prompt = prompt.map(Arc::new).or_else(|| was.prompt.clone());
        Ok(RowChange::between(
            Some(was),
            Some(skyhook_display::Told { row, prompt }),
        ))
    }
}

/// One failed change must not undo another session's or account's write.
fn isolated<T>(db: &Db, write: impl FnOnce() -> DbResult<T>) -> DbResult<Option<T>> {
    db.execute("SAVEPOINT told", Vec::new())?;
    let value = match write() {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::error!(%error, "could not save a change from a session");
            db.execute("ROLLBACK TO told", Vec::new())?;
            None
        }
    };
    db.execute("RELEASE told", Vec::new())?;
    Ok(value)
}

impl Server {
    /// Write the row `session` told, held as `held` says, to the index.
    pub(super) fn listed(
        self: &Arc<Self>,
        session: (AccountId, SessionId),
        summary: SessionSummary,
        held: Held,
    ) {
        self.tell(|listing| {
            listing.told.entry(session).or_default().row = Some((summary, Some(held)))
        });
    }

    /// Write `prompt`, the opening of `account`'s `session`'s first prompt, to the index.
    pub(super) fn prompted(
        self: &Arc<Self>,
        account: AccountId,
        session: SessionId,
        prompt: FirstPrompt,
    ) {
        self.tell(|listing| {
            listing.told.entry((account, session)).or_default().prompt = Some(Arc::new(prompt))
        });
    }

    pub(super) fn selected(self: &Arc<Self>, account: AccountId, saved: Saved) {
        self.tell(|listing| listing.selections.push((account, saved)));
    }

    fn tell(self: &Arc<Self>, told: impl FnOnce(&mut Listing)) {
        let mut listing = self.listing.lock().unwrap();
        told(&mut listing);
        if !std::mem::replace(&mut listing.writing, true) {
            drop(self.tasks.spawn(self.clone().write_listed()));
        }
    }

    /// Keep failed rows under newer changes for the next telling. A failed
    /// preference write doesn't block later acceptances.
    async fn write_listed(self: Arc<Self>) {
        loop {
            // Retain the batch until commit, without copying every row for rollback.
            let kept = Arc::new(Mutex::new(HashMap::new()));
            let (server, taken) = (self.clone(), kept.clone());
            let write = move |db: &Db| {
                let mut taken = taken.lock().unwrap();
                let selections = {
                    let mut listing = server.listing.lock().unwrap();
                    *taken = std::mem::take(&mut listing.told);
                    std::mem::take(&mut listing.selections)
                };
                let (mut changes, mut failed) = (Vec::new(), HashMap::new());
                for (&session, told) in &*taken {
                    let written = isolated(db, || {
                        told.write(db, session, server.links.notices.listing(session.0))
                    })?;
                    match written {
                        Some(changed) => changes.extend(changed.map(|change| (session.0, change))),
                        None => {
                            failed.insert(session, told.clone());
                        }
                    }
                }
                let mut saved = Vec::new();
                for (account, entry) in selections {
                    let save = || {
                        preferences::submit(
                            db,
                            account.0,
                            entry.peer,
                            &entry.path,
                            &entry.product,
                            &entry.selection,
                        )
                    };
                    if isolated(db, save)?.is_some() {
                        saved.push((account, entry));
                    }
                }
                Ok::<_, DbError>((changes, failed, saved))
            };
            let notices = self.links.notices.clone();
            let pushed = move |(changes, failed, saved)| {
                for (account, selection) in saved {
                    notices.saved(account, selection);
                }
                notices.push(changes);
                failed
            };
            let result = self.layers.system.write_told(write, pushed).await;
            let mut listing = self.listing.lock().unwrap();
            let committed = result.is_ok();
            let failed = match result {
                Ok(failed) if failed.is_empty() && !listing.told.is_empty() => continue,
                Ok(failed) => failed,
                Err(error) => {
                    tracing::error!(%error, "session changes were not written");
                    std::mem::take(&mut *kept.lock().unwrap())
                }
            };
            for (session, older) in failed {
                let newer = listing.told.entry(session).or_default();
                newer.row = newer.row.take().or(older.row);
                newer.prompt = newer.prompt.take().or(older.prompt);
            }
            if committed && !listing.selections.is_empty() {
                continue;
            }
            listing.writing = false;
            return;
        }
    }

    /// Restore open and provisional rows and first prompts from their journals. An
    /// unreadable journal leaves a provisional closed row for the next start to retry.
    pub(crate) async fn settle_rows(&self) -> Result<(), DbError> {
        let unsettled = self.layers.system.read(index::unsettled).await?;
        let products = self.configs.products();
        let mut settled = Vec::with_capacity(unsettled.len());
        for (account, session, product, last) in unsettled {
            let sessions = self.layers.sessions(account);
            let read = match products.get(&product) {
                Ok(hosted) => {
                    SessionStore::found(&sessions, session, &product, hosted.schema(), true)
                        .await
                        .ok()
                }
                Err(_) => None,
            };
            let (summary, held, prompt) = match (read, last) {
                (Some((summary, prompt)), _) => (summary, Some(Held::Free), prompt),
                (None, Some(last)) => (last.closed(), None, None),
                (None, None) => continue,
            };
            let row = Some((summary, held));
            settled.push((
                (account, session),
                Told {
                    row,
                    prompt: prompt.map(Arc::new),
                },
            ));
        }
        let write = move |db: &Db| {
            for (session, told) in settled {
                told.write(db, session, None)?;
            }
            Ok(())
        };
        self.layers.system.write(write).await
    }
}

#[cfg(test)]
pub(super) mod tests {

    use skyhook_display::session::{Asking, RootTurn, SessionTitle, TitleSource};
    use skyhook_display::{Chats, List, ListPage, ListQuery, Place, Rename, Shutdown};
    use tokio::sync::broadcast::error::TryRecvError;

    use super::*;
    use crate::{
        account::tests::caller,
        sessions::{
            index::{Rooted, Scope},
            tests::{Hosted, SPEAKS, directory, open, prompt, registered, tether},
        },
        tests::{bounded, until},
    };

    /// What `account` lists of the products hosted here, from no terminal.
    pub(in crate::sessions) fn scope(hosted: &Hosted, account: AccountId) -> Scope {
        Scope {
            account,
            narrowed: None,
            hosted: hosted.app.configs.products().hosts().cloned().collect(),
            chats: vec!["skyhook-chat".parse().unwrap()],
        }
    }

    /// The page of `account`'s sessions `query` asks for, as the index holds them.
    async fn page(hosted: &Hosted, account: AccountId, query: ListQuery) -> ListPage {
        let scope = scope(hosted, account);
        let read = move |db: &Db| index::page(db, &scope, &query);
        hosted.app.layers.system.read(read).await.unwrap()
    }

    /// Hold the system store's writer turn until what this answers is dropped.
    async fn hold(hosted: &Hosted) -> std::sync::mpsc::Sender<()> {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (entered, holding) = tokio::sync::oneshot::channel();
        let system = hosted.app.layers.system.clone();
        tokio::spawn(async move {
            let held = move |_: &Db| {
                entered.send(()).unwrap();
                let _ = released.recv();
                Ok::<_, DbError>(())
            };
            system.write(held).await.unwrap();
        });
        bounded(holding).await.unwrap();
        release
    }

    /// Until the writer finishes, successfully or not.
    pub(in crate::sessions) async fn settled(hosted: &Hosted) {
        until(async || {
            let listing = hosted.app.listing.lock().unwrap();
            (!listing.writing).then_some(())
        })
        .await;
    }

    fn titled(text: &str) -> SessionSummary {
        SessionSummary {
            title: Some(SessionTitle {
                text: text.into(),
                source: TitleSource::User,
            }),
            last_millis: 1,
            entries: 0,
            mode: None,
            turn: RootTurn::Idle,
            asking: Asking::default(),
            reply: None,
        }
    }

    /// A row a session tells is written before what it changed is pushed: told while the
    /// store's writer is busy, it waits, nothing pushed, until the write that holds it
    /// commits, and is pushed as the change from the row the index held to the one it
    /// holds then.
    #[tokio::test]
    async fn a_told_row_is_in_the_index_before_its_change_is_pushed() {
        let hosted = Hosted::start().await;
        let alice = hosted.app.accounts.named("alice").await.id;
        let web = hosted.connect("alice").await;
        let viewer = open(&web, Place::Scratch, None).await.unwrap();
        let session = viewer.facts().id;
        settled(&hosted).await;
        let mut pushed = hosted.app.links.notices.rows(alice, false);
        let release = hold(&hosted).await;
        let title = Some("named".to_owned());
        bounded(viewer.call(Rename { title })).await.unwrap();
        until(async || {
            let listing = hosted.app.listing.lock().unwrap();
            let (row, _) = listing.told.get(&(alice, session))?.row.as_ref()?;
            let title = row.title.as_ref()?;
            (title.text.as_ref() == "named").then_some(())
        })
        .await;
        assert_eq!(pushed.try_recv().err(), Some(TryRecvError::Empty));
        drop(release);
        let first = bounded(pushed.recv()).await.unwrap();
        let [RowChange::Changed { was, now }] = &first[..] else {
            panic!("one row changed: {first:?}");
        };
        let rows = page(&hosted, alice, List::newest().query).await.rows;
        let row = rows.into_iter().find(|row| row.id == session).unwrap();
        assert_eq!((was.row.summary.title.as_ref(), &now.row), (None, &row));
        assert_eq!(row.summary.title.unwrap().text.as_ref(), "named");

        // Compare a projection that must pass through the database conversion
        // to the committed row, not to the original report.
        let mut reported = titled("a\0title");
        reported.mode = Some("plan\0more".parse().unwrap());
        hosted.app.listed((alice, session), reported, Held::Here);
        let changed = bounded(pushed.recv()).await.unwrap();
        let [RowChange::Changed { now, .. }] = &changed[..] else {
            panic!("one row changed: {changed:?}");
        };
        assert_eq!(
            page(&hosted, alice, List::newest().query).await.rows,
            std::slice::from_ref(&now.row)
        );
    }

    /// A subscription's first page, read as a session's rows are written beside it, holds
    /// each write once, in the page or pushed after it: once the writes are done, each
    /// list and its counts are what a fresh read shows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_first_page_read_as_rows_are_written_holds_each_write_once() {
        use futures_util::FutureExt;
        use skyhook_display::SessionList;
        let hosted = Hosted::start().await;
        let alice = caller(&hosted.app.accounts, "alice").await;
        let session = SessionId::from_bytes([1; 16]);
        let account = alice.account.id;
        let insert = move |db: &Db| {
            let (product, rooted) = ("skyhook".parse().unwrap(), Rooted::Scratch);
            index::insert(db, (account, session), &product, &rooted)
        };
        hosted.app.layers.system.write(insert).await.unwrap();
        let sessions = bounded(hosted.app.connect(alice))
            .await
            .ok()
            .unwrap()
            .sessions;
        let (landing, mut landed) = tokio::sync::watch::channel(0);
        let subscribing = tokio::spawn(async move {
            let mut subscribed = Vec::new();
            let mut query = List::newest().query;
            while !landing.is_closed() {
                query.search = subscribed
                    .len()
                    .is_multiple_of(2)
                    .then(|| "walrus".parse().unwrap());
                let (page, subscription) = sessions.subscribe_list(query.clone()).await?;
                subscribed.push((SessionList::of(&query, page), subscription));
                landing.send_replace(subscribed.len());
            }
            Ok::<_, skyhook_display::Refusal>(subscribed)
        });
        // Both lists and searches cross the first prompt's arrival. Fewer writes
        // than a subscription is kept, so none lags.
        for last in 0..40 {
            // Two subscribes landed since the last write settled: the second began after
            // it, so a page is read between each two writes.
            let begun = *landed.borrow();
            bounded(landed.wait_for(|&landed| landed >= begun + 2))
                .await
                .unwrap();
            let turn = match last % 2 {
                0 => RootTurn::Working { since: last },
                _ => RootTurn::Idle,
            };
            let row = SessionSummary {
                last_millis: last,
                turn,
                ..titled("told")
            };
            if last == 10 {
                hosted
                    .app
                    .prompted(account, session, FirstPrompt::of("find the Walrus"));
            }
            hosted.app.listed((account, session), row, Held::Here);
            settled(&hosted).await;
        }
        drop(landed);
        let subscribed = bounded(subscribing).await.unwrap().unwrap();
        let fresh = page(&hosted, account, List::newest().query).await;
        for (mut list, mut subscription) in subscribed {
            // Every push is sent by now: what is not ready was never pushed, as the
            // budget of a task that takes many is not asked.
            while let Some(push) = tokio::task::unconstrained(subscription.recv()).now_or_never() {
                list.apply(push.unwrap());
            }
            assert_eq!(
                (list.rows(), list.counts()),
                (&fresh.rows[..], fresh.counts.as_ref())
            );
        }
    }

    /// The sessions a search for `text` finds of `account`'s, as the index holds them.
    async fn found(hosted: &Hosted, account: AccountId, text: &str) -> Vec<SessionId> {
        let mut query = List::newest().query;
        query.search = Some(text.parse().unwrap());
        let rows = page(hosted, account, query).await.rows;
        rows.into_iter().map(|row| row.id).collect()
    }

    /// A row left before its first report or while open reads closed even when its
    /// journal is missing. A later start restores its summary and first prompt.
    #[tokio::test]
    async fn a_start_settles_unreported_and_open_rows() {
        let mut hosted = Hosted::start().await;
        let alice = hosted.app.accounts.named("alice").await.id;
        let web = hosted.connect("alice").await;
        let viewer = open(&web, Place::Scratch, None).await.unwrap();
        let session = viewer.facts().id;
        // A title given before the first prompt leaves it searchable by the prompt.
        let title = Some("named".to_owned());
        bounded(viewer.call(Rename { title })).await.unwrap();
        let answered = prompt(&viewer, "find the walrus", Vec::new());
        hosted.model.asked().await;
        hosted.model.says("done");
        bounded(answered).await.unwrap().unwrap();
        let mut list = List::newest();
        list.query.search = Some("Walrus".parse().unwrap());
        let matched = until(async || {
            let rows = web.call(list.clone()).await.unwrap().rows;
            rows.into_iter().find(|row| row.id == session)
        })
        .await;
        assert_eq!(matched.summary.title.unwrap().text.as_ref(), "named");
        bounded(viewer.call(Shutdown)).await.unwrap();
        drop((viewer, web));
        hosted.stop().await;
        let row = async |hosted: &Hosted| {
            let rows = page(hosted, alice, List::newest().query).await.rows;
            rows.into_iter().find(|row| row.id == session).unwrap()
        };
        let closed = row(&hosted).await;
        let directory = hosted.app.layers.sessions(alice).join(session.to_string());
        let aside = directory.with_extension("aside");
        let start = async || {
            let settings = crate::tests::settings(&hosted.data);
            let products = crate::config::tests::products();
            let web = crate::WebClient::default();
            bounded(Server::start(settings, |_| None, products, web))
                .await
                .unwrap()
        };
        for reported in [false, true] {
            // Recreate the record as it stood before the first report, or after one
            // while working. Neither has the prompt yet.
            let product = closed.product.clone();
            let left = SessionSummary {
                turn: RootTurn::Working { since: 1 },
                asking: Asking {
                    approvals: 1,
                    questions: 1,
                },
                ..closed.summary.clone()
            };
            let write = move |db: &Db| {
                index::delete(db, session)?;
                let key = (alice, session);
                index::insert(db, key, &product, &Rooted::Scratch)?;
                if reported {
                    index::write(db, key, &left, Some(Held::Here))?;
                }
                Ok::<_, DbError>(())
            };
            hosted.app.layers.system.write(write).await.unwrap();
            let before = row(&hosted).await;
            assert_eq!(before.held, if reported { Held::Here } else { Held::Free });
            std::fs::rename(&directory, &aside).unwrap();
            drop(start().await);
            let fallback = row(&hosted).await;
            assert_eq!(fallback.held, Held::Free);
            assert_eq!(fallback.summary, before.summary.closed());

            std::fs::rename(&aside, &directory).unwrap();
            drop(start().await);
            assert_eq!(row(&hosted).await, closed);
            assert_eq!(found(&hosted, alice, "walrus").await, [session]);
        }
    }

    /// A session of a product its profile presents as a chat is listed as a chat, and
    /// its row carries the start of its newest answer; one presented as work is listed
    /// as work, and its row carries none.
    #[tokio::test]
    async fn a_chat_is_listed_as_a_chat_with_its_reply() {
        let mut hosted = Hosted::start().await;
        let alice = hosted.app.accounts.named("alice").await.id;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let web = hosted.connect("alice").await;
        let answer = async |hosted: &mut Hosted, viewer: &skyhook::display::Viewer| {
            let answered = prompt(viewer, "find the walrus", Vec::new());
            hosted.model.asked().await;
            hosted.model.says("Here it is\nand more");
            bounded(answered).await.unwrap().unwrap();
        };
        let chat = open(&web, Place::Scratch, None).await.unwrap();
        answer(&mut hosted, &chat).await;
        let work = terminal.open("skyhook").await;
        answer(&mut hosted, &work).await;
        let (chat, work) = (chat.facts().id, work.facts().id);
        let listed = async |chats| {
            let mut query = List::newest().query;
            query.filter.chats = chats;
            let rows = page(&hosted, alice, query).await.rows;
            rows.into_iter()
                .map(|row| (row.id, row.summary.reply.map(String::from)))
                .collect::<Vec<_>>()
        };
        let replied = (chat, Some("Here it is".to_owned()));
        until(async || (listed(Chats::Only).await == [replied.clone()]).then_some(())).await;
        until(async || (listed(Chats::Hidden).await == [(work, None)]).then_some(())).await;
    }

    /// What a write fails to write is put back, the other sessions' rows of it written,
    /// and the writer stops rather than ask a failing store again at once: the next
    /// telling writes it, under what was told since.
    #[tokio::test]
    async fn what_a_write_fails_to_write_is_written_with_the_next_telling() {
        let hosted = Hosted::start().await;
        let app = &hosted.app;
        let alice = app.accounts.named("alice").await.id;
        let (a, b) = (
            SessionId::from_bytes([1; 16]),
            SessionId::from_bytes([2; 16]),
        );
        let system = &app.layers.system;
        let insert = move |db: &Db| {
            let (product, rooted) = ("skyhook".parse().unwrap(), Rooted::Scratch);
            for session in [a, b] {
                index::insert(db, (alice, session), &product, &rooted)?;
            }
            db.batch(
                "CREATE TEMP TRIGGER refused BEFORE UPDATE ON session BEGIN
                     SELECT CASE NEW.title
                         WHEN 'rollback' THEN RAISE(ROLLBACK, 'whole turn')
                         WHEN 'refused' THEN RAISE(ABORT, 'one session') END;
                 END",
            )
        };
        system.write(insert).await.unwrap();
        let tell = |session, title| app.listed((alice, session), titled(title), Held::Here);
        let titles = async || {
            let rows = page(&hosted, alice, List::newest().query).await.rows;
            let mut titles: Vec<_> = (rows.into_iter())
                .map(|row| (row.id, row.summary.title))
                .collect();
            titles.sort_unstable_by_key(|(id, _)| *id);
            titles
        };
        // Fail BEGIN IMMEDIATE before the writer can take any rows, then roll
        // back a whole turn after it has taken them. Both must retire the writer.
        let configure =
            async |sql: &'static str| system.between(move |db| db.batch(sql)).await.unwrap();
        configure("PRAGMA query_only = ON").await;
        app.prompted(alice, a, FirstPrompt::of("find the walrus"));
        settled(&hosted).await;
        assert!(found(&hosted, alice, "walrus").await.is_empty());
        configure("PRAGMA query_only = OFF").await;
        tell(b, "rollback");
        settled(&hosted).await;
        assert_eq!(titles().await, [(a, None), (b, None)]);
        assert!(found(&hosted, alice, "walrus").await.is_empty());

        // A's savepoint fails, but B's newest row and prompt commit together.
        let release = hold(&hosted).await;
        tell(a, "refused");
        tell(b, "older");
        app.prompted(alice, b, FirstPrompt::of("a wombat"));
        tell(b, "b");
        drop(release);
        settled(&hosted).await;
        assert_eq!(titles().await, [(a, None), (b, titled("b").title)]);
        assert_eq!(found(&hosted, alice, "WOMBAT").await, [b]);
        assert!(found(&hosted, alice, "walrus").await.is_empty());
        system
            .write(|db| db.batch("DROP TRIGGER refused"))
            .await
            .unwrap();
        tell(b, "b again");
        settled(&hosted).await;
        let written = [(a, titled("refused").title), (b, titled("b again").title)];
        assert_eq!(titles().await, written);
        assert_eq!(found(&hosted, alice, "walrus").await, [a]);
    }
}
