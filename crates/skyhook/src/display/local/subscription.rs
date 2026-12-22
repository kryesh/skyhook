//! Subscriptions taken in this process: to the list and live activity of the sessions a
//! host keeps, to the accounts it keeps, to the hosts it lists, to the configuration its
//! front end's account runs its sessions with, and to a draft's catalog.
use super::{
    AccountsListing, ConfigurationListing, HostsListing, HostsTold, Listing, RowStream, Sessions,
};
use skyhook_display::config::row::Named;
use skyhook_display::config::skill::TheirSkills;
use skyhook_display::{
    Draft, DraftCatalog, Hosts, HostsPush, List, ListPage, ListPush, ListQuery, Missed, PageRows,
    Perform, Refusal, SessionActivity, Window, codec,
};
use std::collections::VecDeque;
use tokio::sync::broadcast::{self, error::RecvError};

/// A subscription to a list of the sessions a host keeps, taken in this process: what
/// changes of the rows its subscriber holds, as the host tells it. It holds no row.
pub struct ListSubscription {
    sessions: Sessions,
    window: Window,
    /// What the host tells of its rows, none where it tells nothing.
    told: Option<RowStream>,
    /// Pending reads, in request order. A single fresh subscription answers them all.
    extending: VecDeque<PageRows>,
    /// Set once it fell behind what the host told: it is read afresh before anything else.
    lagged: bool,
}

impl Sessions {
    pub async fn subscribe_selection(
        &self,
        request: skyhook_display::PreferencesFor,
    ) -> Result<super::Following<Option<skyhook_display::Selection>>, Refusal> {
        self.admit().await?;
        self.offers(&request.product, request.place.kind())?;
        self.host().subscribe_selection(request).await
    }

    /// Subscribe to the list `query` asks for: its first page, and what keeps it.
    pub async fn subscribe_list(
        &self,
        query: ListQuery,
    ) -> Result<(ListPage, ListSubscription), Refusal> {
        self.admit().await?;
        let (page, told) = match self.host().subscribe_list(&query) {
            Some(listing) => {
                let Listing { page, rows } = listing.await?;
                (page, Some(rows))
            }
            None => {
                let list = List {
                    query: query.clone(),
                };
                (list.perform(self).await?, None)
            }
        };
        let subscription = ListSubscription {
            sessions: self.clone(),
            window: Window::of(query, &page),
            told,
            extending: VecDeque::new(),
            lagged: false,
        };
        Ok((page, subscription))
    }

    /// Subscribe to the accounts the front end may see, once the host admits it: each, and
    /// what changes of them after.
    pub async fn subscribe_accounts(&self) -> Result<AccountsListing, Refusal> {
        self.admit().await?;
        self.host().subscribe_accounts().await
    }

    /// Subscribe to the configuration of `document` the front end's account runs its
    /// sessions with, once the host admits it: every entry, and what changes of them after,
    /// with every other account's skills where `theirs` shows them.
    pub async fn subscribe_configuration(
        &self,
        document: Named,
        theirs: TheirSkills,
    ) -> Result<ConfigurationListing, Refusal> {
        self.admit().await?;
        self.host().subscribe_configuration(document, theirs).await
    }

    /// Subscribe to the catalog `draft` asks for: as it is now, and again each time it is
    /// another. What the host tells is followed before the catalog is read, so a change
    /// after that read is told, and one before it is in it.
    pub async fn subscribe_draft(
        &self,
        draft: Draft,
    ) -> Result<(DraftCatalog, DraftSubscription), Refusal> {
        let told = self.host().reconfigured();
        let catalog = draft.clone().perform(self).await?;
        let sent = codec::encode(&Ok::<_, Refusal>(&catalog))?;
        let subscription = DraftSubscription {
            sessions: self.clone(),
            draft,
            told,
            sent,
            due: false,
        };
        Ok((catalog, subscription))
    }
}

impl RowStream {
    /// The next live transitions, without holding any page. On lag the client subscribes
    /// afresh rather than replaying part of the backlog.
    pub(in crate::display) async fn activity(&mut self) -> Result<Vec<SessionActivity>, Missed> {
        loop {
            let changes = self.changes.recv().await?;
            let activity: Vec<_> = changes
                .iter()
                .filter_map(|change| change.activity(&*self.presents))
                .collect();
            if !activity.is_empty() {
                return Ok(activity);
            }
        }
    }
}

impl ListSubscription {
    /// Hold `rows` more of the list: they follow as [`ListPush::Extended`].
    pub fn extend(&mut self, rows: PageRows) {
        self.window.request(rows);
        self.extending.push_back(rows);
    }

    /// What changed next of what its subscriber holds, once something has. One that fell
    /// behind what its host told, or could not read what it was asked to hold, reads its
    /// first page afresh and yields it as lagged; refused that, it ends as lagged, and the
    /// next call asks again. Cancelling it loses nothing.
    pub async fn recv(&mut self) -> Result<ListPush, Missed> {
        loop {
            if self.lagged {
                let fresh = self.sessions.subscribe_list(self.window.resumed()).await;
                let (page, subscription) = fresh.map_err(|_| Missed::Lagged)?;
                *self = subscription;
                return Ok(ListPush::Lagged(page));
            }
            if let Some(&rows) = self.extending.front() {
                let extended = match self.window.extension(rows) {
                    Some(query) => self.extended(query).await,
                    None => Ok(ListPage {
                        rows: Vec::new(),
                        counts: None,
                        next: None,
                    }),
                };
                let Ok(page) = extended else {
                    self.lagged = true;
                    continue;
                };
                self.extending.pop_front();
                self.window.extended(&page);
                return Ok(ListPush::Extended(page));
            }
            let Some(RowStream { changes, presents }) = &mut self.told else {
                return std::future::pending().await;
            };
            match changes.recv().await {
                Ok(changed) => {
                    if let Some(delta) = self.window.changed(&changed, &**presents) {
                        return Ok(ListPush::Changed(delta));
                    }
                }
                Err(RecvError::Lagged(_)) => self.lagged = true,
                Err(RecvError::Closed) => self.told = None,
            }
        }
    }

    /// The page `query` reads, once the host admits it.
    async fn extended(&self, query: ListQuery) -> Result<ListPage, Refusal> {
        self.sessions.admit().await?;
        List { query }.perform(&self.sessions).await
    }
}

/// A subscription to the hosts a host lists, taken in this process: what changes of them,
/// as the host tells it. It holds no row.
pub struct HostsSubscription {
    sessions: Sessions,
    /// What the host tells of them, none where it tells nothing.
    told: Option<broadcast::Receiver<HostsTold>>,
    /// Set once it fell behind what the host told, or was told to: it is read afresh
    /// before anything else.
    lagged: bool,
}

impl Sessions {
    /// Subscribe to the hosts the host lists: every row, and what keeps them.
    pub async fn subscribe_hosts(&self) -> Result<(Hosts, HostsSubscription), Refusal> {
        self.admit().await?;
        let (hosts, told) = match self.host().subscribe_hosts() {
            Some(listing) => {
                let HostsListing { hosts, told } = listing.await?;
                (hosts, Some(told))
            }
            None => (Hosts::default(), None),
        };
        let subscription = HostsSubscription {
            sessions: self.clone(),
            told,
            lagged: false,
        };
        Ok((hosts, subscription))
    }
}

impl HostsSubscription {
    /// What changed next of the hosts, once something has. One that fell behind what its
    /// host told, or was told what it may list changed as a whole, reads them afresh and
    /// yields them as lagged; refused that, it ends as lagged, and the next call asks
    /// again. Cancelling it loses nothing.
    pub async fn recv(&mut self) -> Result<HostsPush, Missed> {
        loop {
            if self.lagged {
                let fresh = self.sessions.subscribe_hosts().await;
                let (hosts, subscription) = fresh.map_err(|_| Missed::Lagged)?;
                *self = subscription;
                return Ok(HostsPush::Lagged(hosts));
            }
            let Some(told) = &mut self.told else {
                return std::future::pending().await;
            };
            match told.recv().await {
                Ok(HostsTold::Changed(deltas)) => return Ok(HostsPush::Changed(deltas.to_vec())),
                Ok(HostsTold::Afresh) | Err(RecvError::Lagged(_)) => self.lagged = true,
                Err(RecvError::Closed) => self.told = None,
            }
        }
    }
}

/// A subscription to a draft's catalog, taken in this process: what the draft answers
/// again each time its host tells of a change of the shared configuration or the draft's
/// product's settings, where the answer is another: the catalog or the refusal an opening
/// would get.
pub struct DraftSubscription {
    sessions: Sessions,
    draft: Draft,
    /// What the host tells, none where it tells nothing.
    told: Option<broadcast::Receiver<Named>>,
    /// The encoding of the answer last yielded, which another is told apart from.
    sent: Vec<u8>,
    /// Set once the host told of a change the draft is not read again since, so a read
    /// that was cancelled is made again.
    due: bool,
}

impl DraftSubscription {
    /// The draft's answer next yielded, once it is another. Cancelling it loses nothing.
    pub async fn recv(&mut self) -> Result<Result<DraftCatalog, Refusal>, Missed> {
        self.changed().await.map(|(answer, _)| answer)
    }

    /// Declaration order matters in a catalog. The encoding that distinguishes
    /// reorders is also exactly what a remote subscriber is sent.
    pub(in crate::display) async fn changed(
        &mut self,
    ) -> Result<(Result<DraftCatalog, Refusal>, &[u8]), Missed> {
        loop {
            if self.due {
                // Read once for everything already queued. Follow from that point before
                // starting the read, so changes while it runs still get their own read.
                if let Some(told) = &mut self.told {
                    *told = told.resubscribe();
                }
                let answer = self.draft.clone().perform(&self.sessions).await;
                self.due = false;
                let encoded = codec::encode(&answer).map_err(|_| Missed::Disconnected)?;
                if encoded != self.sent {
                    self.sent = encoded;
                    return Ok((answer, &self.sent));
                }
            }
            let Some(told) = &mut self.told else {
                return std::future::pending().await;
            };
            match told.recv().await {
                Ok(Named::Product(product)) if product != self.draft.product => {}
                Ok(_) | Err(RecvError::Lagged(_)) => self.due = true,
                Err(RecvError::Closed) => self.told = None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::Telling;
    use super::*;
    use crate::launch::tests::skyhook;
    use crate::tests::bounded;
    use futures_util::FutureExt;
    use skyhook_display::tool::policy::ModeCapabilities;
    use skyhook_display::{Attendance, DraftPlace, Place};
    use std::sync::atomic::Ordering;
    use tokio::sync::Semaphore;

    /// A change the host told is the subscription's until its answer is read: a call
    /// given up on while it reads the draft again loses nothing, and the next yields the
    /// answer.
    #[tokio::test]
    async fn a_change_a_cancelled_call_was_told_is_answered_by_the_next() {
        let root = tempfile::tempdir().unwrap();
        let host = Telling::new(root.path(), Vec::new(), 4);
        let draft = Draft {
            product: skyhook().profile().host,
            place: DraftPlace::from(&Place::Own),
            attendance: Attendance::Attended,
            blocked: ModeCapabilities::empty(),
        };
        let sessions = host.sessions();
        let (_, mut subscription) = bounded(sessions.subscribe_draft(draft)).await.unwrap();
        host.drafts.forget_permits(Semaphore::MAX_PERMITS);
        host.refusing.store(true, Ordering::SeqCst);
        host.reconfigured.send(Named::Config).unwrap();
        let next = subscription.recv().now_or_never();
        assert!(next.is_none(), "the read waits");
        let mut next = Box::pin(subscription.recv());
        assert!(next.as_mut().now_or_never().is_none());
        for _ in 0..15 {
            host.reconfigured.send(Named::Config).unwrap();
        }
        host.drafts.add_permits(1);
        let answer = bounded(next).await.unwrap();
        assert_eq!(answer.err(), Some(Refusal::Said("reconfigured".to_owned())));
        // Even a burst that outruns the subscription during the previous read needs
        // one more read, and only one. A different product doesn't need one at all.
        host.refusing.store(false, Ordering::SeqCst);
        host.drafts.add_permits(2);
        bounded(subscription.recv()).await.unwrap().unwrap();
        host.reconfigured
            .send(Named::Product("other".parse().unwrap()))
            .unwrap();
        assert!(subscription.recv().now_or_never().is_none());
        assert_eq!(host.drafts.available_permits(), 1);
    }
}
