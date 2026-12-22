//! The pages a product shows of its sessions: an open session's views, followed as they
//! change, and its saved sessions read without opening them.
use crate::display::local::{Open, Sessions, Viewer};
use crate::display::subscription;
use skyhook_display::product::page::{Disclosed, Page};
use skyhook_display::session::{ObservedEvent, RuntimeEvent};
use skyhook_display::{Closure, Inspect, Missed, Survey};
use skyhook_display::{Perform, Refusal, Supplied};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::watch;
use tokio::time::Instant;

/// How long a product may take to read one page.
const REFRESH: Duration = Duration::from_secs(10);

/// How long a subscription rests after a read. A run can write many times a second, and each
/// read is of the whole page.
const REST: Duration = Duration::from_millis(250);

impl Perform<Sessions> for Survey {
    async fn perform(self, on: &Sessions) -> Result<Page, Refusal> {
        let held = on.product(&self.product)?;
        let kept = on.host().kept(None).await?.into_iter();
        let ids = kept.filter(|kept| kept.product == self.product);
        let ids = ids.map(|kept| kept.session).collect();
        Ok(held.survey(on.host().sessions(), ids, self.open).await?)
    }
}

impl Perform<Sessions> for Inspect {
    async fn perform(self, on: &Sessions) -> Result<Page, Refusal> {
        let held = on.product(&on.kept(self.session).await?.product)?;
        let read = held.inspect(self.view, on.host().sessions(), self.session, self.open);
        Ok(read.await?)
    }
}

/// Holding it is what reads one page of an open session at a time, whichever of its
/// subscriptions asks.
pub(in crate::display) type Pages = tokio::sync::Mutex<()>;

/// A subscription to a product's page of a session open in this process, after the page
/// first supplied: the page is read again once the product's tables are written or a
/// job of the session moves, at most once every [`REST`], and yielded when the product
/// supplies another. It holds nothing of the session, and ends as the session closes.
pub struct PageSubscription {
    open: Weak<Open>,
    view: usize,
    disclosed: Disclosed,
    /// What was last yielded, or supplied first: a read that supplies it again yields
    /// nothing.
    last: Supplied,
    next: Next,
    /// When the page may be read again.
    rested: Instant,
    ending: watch::Receiver<Option<Closure>>,
}

/// When to read again. A read stays due until it finishes, even if cancelled.
enum Next {
    Unoffered,
    Due,
    After(Moves),
}

/// What tells a page's subscription that what the page shows may have moved.
struct Moves {
    /// The product's tables' writes; none where the session has none.
    written: Option<watch::Receiver<u64>>,
    /// What the session publishes, of which a job's move is told.
    published: broadcast::Receiver<ObservedEvent>,
}

impl Moves {
    /// Once the product's tables were written or a job moved; `Err` once the session
    /// publishes no more.
    async fn moved(&mut self) -> Result<(), ()> {
        let Self { written, published } = self;
        let written = async {
            if let Some(written) = written
                && written.changed().await.is_ok()
            {
                return;
            }
            // Nothing to follow, or the tables are gone with the session.
            std::future::pending().await
        };
        let job = async {
            loop {
                match published.recv().await {
                    Ok(ObservedEvent {
                        event: RuntimeEvent::Job(_),
                        ..
                    })
                    | Err(RecvError::Lagged(_)) => return Ok(()),
                    Ok(_) => {}
                    Err(RecvError::Closed) => return Err(()),
                }
            }
        };
        tokio::select! {
            () = written => Ok(()),
            job = job => job,
        }
    }
}

impl Viewer {
    /// Subscribe to the product's view `view` of the session, with what `disclosed`
    /// shows: the page as its product supplies it, and what supplies it again each time
    /// it is another.
    pub async fn subscribe_page(
        &self,
        view: usize,
        mut disclosed: Disclosed,
    ) -> Result<(Supplied, PageSubscription), Refusal> {
        self.ended()?;
        let open = self.open();
        let (first, next) = if view < open.extension.views().len() {
            PageSubscription::read(open, view, &mut disclosed).await
        } else {
            (
                Supplied::Failed(crate::product::unoffered().into()),
                Next::Unoffered,
            )
        };
        let subscription = PageSubscription {
            open: Arc::downgrade(open),
            view,
            disclosed,
            last: first.clone(),
            next,
            rested: Instant::now() + REST,
            ending: open.ending.clone(),
        };
        Ok((first, subscription))
    }
}

impl PageSubscription {
    /// One read answers every move before its turn, including while queued. Follow
    /// from just before the refresh so a move during it still prompts another read.
    async fn read(open: &Open, view: usize, disclosed: &mut Disclosed) -> (Supplied, Next) {
        let _turn = open.pages.lock().await;
        let store = open.session.store();
        let moves = Moves {
            written: store.extension().and_then(|tables| tables.written()),
            published: store.published(),
        };
        let supplied = Self::refresh(open, view, disclosed).await;
        (supplied, Next::After(moves))
    }

    /// Only a successful read settles the first section. Until then the next move
    /// retries it; once settled, even a cancelled read keeps that choice.
    async fn refresh(open: &Open, view: usize, disclosed: &mut Disclosed) -> Supplied {
        loop {
            let refresh = open
                .extension
                .refresh(view, open.session.clone(), disclosed.clone());
            let page = match tokio::time::timeout(REFRESH, refresh).await {
                Ok(Ok(page)) => page,
                Ok(Err(error)) => return Supplied::Failed(error.into()),
                Err(_) => return Supplied::Failed(Refusal::RefreshTimedOut),
            };
            if *disclosed == Disclosed::first() {
                *disclosed = Disclosed::first().settled(&page);
                if *disclosed != Disclosed::default() {
                    continue;
                }
            }
            return Supplied::Page(page);
        }
    }

    /// The page next supplied, once it is another. Cancelling it loses nothing.
    pub async fn recv(&mut self) -> Result<Supplied, Missed> {
        loop {
            self.moved().await?;
            self.next = Next::Due;
            tokio::select! {
                missed = subscription::ending(&mut self.ending) => return Err(missed),
                () = tokio::time::sleep_until(self.rested) => {}
            }
            let open = self
                .open
                .upgrade()
                .ok_or_else(|| subscription::closed(&self.ending))?;
            let (supplied, next) = Self::read(&open, self.view, &mut self.disclosed).await;
            drop(open);
            self.next = next;
            self.rested = Instant::now() + REST;
            if supplied != self.last {
                self.last = supplied.clone();
                return Ok(supplied);
            }
        }
    }

    /// Once what the page shows may have moved, or why the session ended.
    async fn moved(&mut self) -> Result<(), Missed> {
        let moves = match &mut self.next {
            Next::Due => return Ok(()),
            Next::Unoffered => return Err(subscription::ending(&mut self.ending).await),
            Next::After(moves) => moves,
        };
        tokio::select! {
            missed = subscription::ending(&mut self.ending) => Err(missed),
            moved = moves.moved() => moved.map_err(|()| subscription::closed(&self.ending)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::SessionHandle;
    use crate::display::local::{Sessions, tests::new};
    use crate::display::serve::tests::{joined, wired};
    use crate::launch::tests::{hosting, producing, skyhook, startup, test_config};
    use crate::product::{HookFuture, SessionContext, SessionExtension, SessionFactory};
    use crate::session::{ExtensionDb, SessionError};
    use crate::tests::bounded;
    use futures_util::FutureExt;
    use skyhook_display::product::page::{Block, Cell, Fact, Section, SectionKey};
    use std::sync::Mutex;
    use tokio::sync::{Semaphore, mpsc};

    /// One view, showing the page it holds once `gate` lets each read through, which tells
    /// as each read begins and as it has taken the page.
    struct Shows {
        page: Mutex<Option<Arc<Page>>>,
        gate: Semaphore,
        began: mpsc::UnboundedSender<Disclosed>,
        read: mpsc::UnboundedSender<()>,
    }

    impl SessionExtension for Shows {
        fn views(&self) -> &[&'static str] {
            &["Shown"]
        }

        fn refresh(
            &self,
            _: usize,
            _: SessionHandle,
            open: Disclosed,
        ) -> HookFuture<'_, Arc<Page>> {
            Box::pin(async move {
                let _ = self.began.send(open);
                drop(self.gate.acquire().await);
                let page = self.page.lock().unwrap().clone();
                let _ = self.read.send(());
                page.ok_or_else(|| "not yet".into())
            })
        }
    }

    /// A product whose sessions keep tables and each show what one [`Shows`] holds.
    struct Showing(Arc<Shows>);

    impl SessionFactory for Showing {
        fn prepare<'a>(
            &'a self,
            config: &'a mut crate::agent::HarnessConfig,
            _: SessionContext<'a>,
        ) -> HookFuture<'a, ()> {
            config.extension = self.0.clone();
            Box::pin(async { Ok(()) })
        }
    }

    /// A page that names `number`.
    fn numbered(number: usize) -> Arc<Page> {
        let fact = Fact {
            label: "page".to_owned(),
            value: Cell::from(number.to_string()).into(),
        };
        Arc::new(Page {
            blocks: vec![Block::Facts(vec![fact])],
        })
    }

    /// A product showing [`numbered`] 0, whose reads are told on the receivers as they
    /// begin and as they have taken the page, and sessions of it that keep its tables.
    fn showing(
        root: &std::path::Path,
    ) -> (
        Arc<Shows>,
        Sessions,
        mpsc::UnboundedReceiver<Disclosed>,
        mpsc::UnboundedReceiver<()>,
    ) {
        let (began, begun) = mpsc::unbounded_channel();
        let (read, taken) = mpsc::unbounded_channel();
        let product = Arc::new(Shows {
            page: Mutex::new(Some(numbered(0))),
            gate: Semaphore::new(Semaphore::MAX_PERMITS),
            began,
            read,
        });
        let mut startup = startup(root, &test_config().into_runtime().unwrap());
        startup.host.product.schema = crate::session::tests::TABLES;
        let startup = producing(startup, Arc::new(Showing(product.clone())));
        let sessions = Sessions::own(skyhook(), startup, hosting(root));
        (product, sessions, begun, taken)
    }

    /// Write a row of the product's tables.
    async fn write(tables: &ExtensionDb) {
        let writer = tables.clone();
        let written = tables.writing(move || {
            writer.write(|db| {
                db.execute("INSERT INTO fixture(note) VALUES ('noted')", Vec::new())?;
                Ok::<_, SessionError>(())
            })
        });
        bounded(written).await.unwrap();
    }

    /// Pass the rest after a read. Sleeping has the timers see the time pass, which
    /// advancing the clock leaves to their next turn.
    async fn rest() {
        tokio::time::pause();
        tokio::time::sleep(REST).await;
        tokio::time::resume();
    }

    /// A page as it was supplied.
    fn page(supplied: Supplied) -> Arc<Page> {
        let Supplied::Page(page) = supplied else {
            panic!("the product supplies its page: {supplied:?}");
        };
        page
    }

    #[tokio::test]
    async fn the_first_successful_page_opens_its_first_section() {
        let root = tempfile::tempdir().unwrap();
        let (product, sessions, mut begun, _taken) = showing(root.path());
        let local = new(&sessions).await;
        let tables = local.session().store().extension().unwrap().clone();
        let subscribe = |view| bounded(local.subscribe_page(view, Disclosed::first()));
        assert!(matches!(subscribe(1).await.unwrap().0, Supplied::Failed(_)));
        *product.page.lock().unwrap() = None;
        let (first, mut subscription) = subscribe(0).await.unwrap();
        assert!(matches!(first, Supplied::Failed(_)));
        assert_eq!(begun.try_recv().unwrap(), Disclosed::first());
        assert!(begun.try_recv().is_err(), "no retry until a move");

        let key = SectionKey::new("items");
        let section = Block::Section(Section {
            key: key.clone(),
            title: "Items".into(),
            summary: None,
            total: 0,
            columns: Vec::new(),
            records: Vec::new(),
        });
        let next = Arc::new(Page {
            blocks: vec![section],
        });
        *product.page.lock().unwrap() = Some(next.clone());
        write(&tables).await;
        assert_eq!(page(bounded(subscription.recv()).await.unwrap()), next);
        assert_eq!(begun.try_recv().unwrap(), Disclosed::first());
        assert_eq!(begun.try_recv().unwrap().limit(&key), Some(Disclosed::PAGE));
        local.session().shutdown().await.unwrap();
    }

    /// A write of the product's tables reads the page again, here and across a
    /// connection: a page the product supplies again, or builds again equal, is pushed
    /// nothing, and another is pushed once. A connection hushed, as cutting it does, is
    /// pushed no page more.
    #[tokio::test]
    async fn a_product_write_pushes_only_a_page_that_differs() {
        let root = tempfile::tempdir().unwrap();
        let (product, sessions, _begun, mut taken) = showing(root.path());
        let local = new(&sessions).await;
        let wired = wired(&sessions).await;
        let across = joined(&wired.client, &local).await;
        let tables = local.session().store().extension().unwrap().clone();
        let viewers = [crate::display::Viewer::Local(local.clone()), across.clone()];
        for (pass, viewer) in viewers.into_iter().enumerate() {
            let subscribed = viewer.subscribe_page(0, Disclosed::default());
            let (first, mut subscription) = bounded(subscribed).await.unwrap();
            bounded(taken.recv()).await.unwrap();
            assert_eq!(*page(first), *numbered(pass));
            let pushed = tokio::spawn(async move { subscription.recv().await });
            write(&tables).await;
            rest().await;
            bounded(taken.recv()).await.unwrap();
            *product.page.lock().unwrap() = Some(numbered(pass));
            write(&tables).await;
            rest().await;
            bounded(taken.recv()).await.unwrap();
            let another = numbered(pass + 1);
            *product.page.lock().unwrap() = Some(another.clone());
            write(&tables).await;
            let pushed = page(bounded(pushed).await.unwrap().unwrap());
            assert_eq!(*pushed, *another, "the page it held is pushed nothing");
            while taken.try_recv().is_ok() {}
        }
        let subscribed = across.subscribe_page(0, Disclosed::default());
        let (_, mut subscription) = bounded(subscribed).await.unwrap();
        wired.hushed.cancel();
        *product.page.lock().unwrap() = Some(numbered(3));
        write(&tables).await;
        let hushed = bounded(subscription.recv()).await;
        assert_eq!(
            hushed.err(),
            Some(Missed::Disconnected),
            "a hushed connection"
        );
        local.session().shutdown().await.unwrap();
    }

    /// A job's move reads the page again; a read cancelled while it is made is made again
    /// with nothing moving since; and one read answers every move told before it.
    #[tokio::test]
    async fn a_job_move_reads_the_page_again_once_for_every_move_told() {
        let root = tempfile::tempdir().unwrap();
        let (product, sessions, mut begun, _taken) = showing(root.path());
        let local = new(&sessions).await;
        let tables = local.session().store().extension().unwrap().clone();
        let jobs = crate::job::JobManager::new(local.session().store().clone());
        let root_agent = local.facts().root.clone();
        let mut moved = Vec::new();
        let job_moves = async |moved: &mut Vec<_>| {
            let spec = crate::tests::job_spec("moved");
            moved.push(jobs.test_running(&root_agent, spec).await);
        };
        let subscribed = local.subscribe_page(0, Disclosed::default());
        let (_, mut subscription) = bounded(subscribed).await.unwrap();
        bounded(begun.recv()).await.unwrap();
        product.gate.forget_permits(Semaphore::MAX_PERMITS);
        job_moves(&mut moved).await;
        rest().await;
        {
            let mut held = std::pin::pin!(subscription.recv());
            assert!(
                (&mut held).now_or_never().is_none(),
                "the read waits at the gate"
            );
            assert!(
                begun.try_recv().is_ok(),
                "a job's move reads the page again"
            );
        }
        *product.page.lock().unwrap() = Some(numbered(1));
        product.gate.add_permits(Semaphore::MAX_PERMITS);
        let again = bounded(subscription.recv()).await.unwrap();
        assert_eq!(
            *page(again),
            *numbered(1),
            "the cancelled read is made again"
        );

        // Two readers queue behind a refresh. Moves while they wait must reach
        // that refresh again, but the queued reads already answer them.
        product.gate.forget_permits(Semaphore::MAX_PERMITS);
        let subscribe = || local.subscribe_page(0, Disclosed::default());
        let mut reading = std::pin::pin!(subscribe());
        assert!(reading.as_mut().now_or_never().is_none());
        write(&tables).await;
        rest().await;
        let mut queued = Box::pin(subscription.recv());
        assert!(queued.as_mut().now_or_never().is_none());
        let mut opening = std::pin::pin!(subscribe());
        assert!(opening.as_mut().now_or_never().is_none());
        for _ in 0..20 {
            write(&tables).await;
            job_moves(&mut moved).await;
        }
        *product.page.lock().unwrap() = Some(numbered(2));
        product.gate.add_permits(Semaphore::MAX_PERMITS);
        let (_, mut first) = bounded(reading).await.unwrap();
        assert_eq!(*page(bounded(queued).await.unwrap()), *numbered(2));
        let (page2, mut opened) = bounded(opening).await.unwrap();
        assert_eq!(*page(page2), *numbered(2));
        *product.page.lock().unwrap() = Some(numbered(3));
        assert_eq!(*page(bounded(first.recv()).await.unwrap()), *numbered(3));
        rest().await;
        for sub in [&mut subscription, &mut opened] {
            assert!(
                sub.recv().now_or_never().is_none(),
                "moves before its turn were answered"
            );
        }
        let reading = Instant::now();
        write(&tables).await;
        assert_eq!(
            *page(bounded(subscription.recv()).await.unwrap()),
            *numbered(3)
        );
        *product.page.lock().unwrap() = Some(numbered(4));
        write(&tables).await;
        assert_eq!(
            *page(bounded(subscription.recv()).await.unwrap()),
            *numbered(4)
        );
        assert!(reading.elapsed() >= REST, "a read rests before the next");
        drop(moved);
        local.session().shutdown().await.unwrap();
    }
}
