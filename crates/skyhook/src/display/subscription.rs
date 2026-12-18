//! Subscribing to what changes: a list of the sessions kept, a product's page of an open
//! session, how its workspace differs from `HEAD` and a job's output a viewer follows, the
//! hosts listed, and a draft's catalog.
use super::{Sessions, Viewer, local};
use skyhook_display::product::page::Disclosed;
use skyhook_display::{
    Closure, Diff, Draft, DraftCatalog, FilesPush, Hosts, HostsPush, Inspected, ListPush, Missed,
    Operation, Output, OutputPush, PageRows, Refusal, Supplied, remote,
};

use tokio::sync::watch;

/// A disappearing instance can still have published events to drain. Only an
/// explicit closure interrupts the stream; otherwise its producer ends it.
pub(super) async fn ending(reason: &mut watch::Receiver<Option<Closure>>) -> Missed {
    let closure = reason.wait_for(Option::is_some).await.map(|value| *value);
    match closure {
        Ok(Some(reason)) => Missed::Closed(reason),
        _ => std::future::pending().await,
    }
}

pub(super) fn closed(reason: &watch::Receiver<Option<Closure>>) -> Missed {
    Missed::Closed(reason.borrow().unwrap_or(Closure::Stopped))
}

/// A subscription to a list of the sessions kept, after its first page: what changes of
/// the rows its subscriber holds, as it changes. It holds no row; one that falls behind
/// what changes yields what it holds afresh, as lagged.
pub enum ListSubscription {
    /// Each boxed: the local one holds the window of rows it tells changes of, and the
    /// remote one the query it asks again.
    Local(Box<local::ListSubscription>),
    Remote(Box<remote::ListSubscription>),
}

impl ListSubscription {
    /// What changed next, once something has. Cancelling it loses nothing.
    pub async fn recv(&mut self) -> Result<ListPush, Missed> {
        match self {
            Self::Local(subscription) => subscription.recv().await,
            Self::Remote(subscription) => subscription.recv().await,
        }
    }

    /// Hold `rows` more of the list: they follow as [`ListPush::Extended`].
    pub fn extend(&mut self, rows: PageRows) {
        match self {
            Self::Local(subscription) => subscription.extend(rows),
            Self::Remote(subscription) => subscription.extend(rows),
        }
    }
}

// Ordinary subscriptions differ only in their arguments, first answer and push.
// The list above also takes extension requests.
macro_rules! subscription {
    ($(#[$doc:meta])* $on:ident::$method:ident($($arg:ident: $ty:ty),*)
        -> ($first:ty, $handle:ident), $push:ty) => {
        impl $on {
            $(#[$doc])*
            pub async fn $method(&self, $($arg: $ty),*) -> Result<($first, $handle), Refusal> {
                Ok(match self {
                    Self::Local(on) => {
                        let (first, stream) = on.$method($($arg),*).await?;
                        (first, $handle::Local(stream))
                    }
                    Self::Remote(on) => {
                        let (first, stream) = on.$method($($arg),*).await?;
                        (first, $handle::Remote(stream))
                    }
                })
            }
        }

        $(#[$doc])*
        pub enum $handle {
            Local(local::$handle),
            Remote(remote::$handle),
        }

        impl $handle {
            /// What changed next, once something has. Cancelling it loses nothing.
            pub async fn recv(&mut self) -> Result<$push, Missed> {
                match self {
                    Self::Local(stream) => stream.recv().await,
                    Self::Remote(stream) => stream.recv().await,
                }
            }
        }
    };
}

subscription!(
    /// A draft's catalog now, then the catalog or its refusal each time that changes.
    Sessions::subscribe_draft(draft: Draft) -> (DraftCatalog, DraftSubscription), Result<DraftCatalog, Refusal>
);
subscription!(
    /// Every listed host, then what changes of them, or every row afresh after lag.
    Sessions::subscribe_hosts() -> (Hosts, HostsSubscription), HostsPush
);
subscription!(
    /// The product's page with the detail `open` shows, then each different page
    /// it supplies, until the session closes.
    Viewer::subscribe_page(view: usize, open: Disclosed) -> (Supplied, PageSubscription), Supplied
);
subscription!(
    /// How the workspace differs from `HEAD` as `diff` asks, then what changes of
    /// that answer as its files change, until the session closes.
    Viewer::subscribe_files(diff: Diff) -> (<Diff as Operation>::Reply, FilesSubscription), FilesPush
);
subscription!(
    /// What `output` reads of the job now, then what changes of it.
    Viewer::follow_output(output: Output) -> (Inspected, OutputSubscription), OutputPush
);
