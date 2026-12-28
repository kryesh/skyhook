//! The operations a target performs for tools: each reads or changes target data in
//! one call, with its guards inside, and answers with typed facts, never text.

mod copy;
mod error;
mod exec;
mod fetch;
mod files;
mod path;
mod relay;
mod search;

pub use copy::{Copied, Copy, CopyFrom, Offer, Uncopied, UncopiedReason};
pub use error::FsError;
pub use exec::{
    Exec, ExecEnd, ExecEvent, ExecStatus, Extent, LiveTail, Program, SpilledStream, StreamRest,
    StreamSpill,
};
pub use fetch::{
    ClientIdentity, ContentType, DownloadStep, Fetch, FetchBody, FetchEvent, FetchOutput,
    FetchStep, Fetched, FetchedBody, Headers, HttpMethod, HttpRequestUrl, Redirect, RedirectPolicy,
    SaveTo, UrlError,
};
pub use files::{
    Content, CreateDir, CreateDirs, Mode, Read, ReadEnd, ReadEvent, ReadMode, ReadPage, ReadRange,
    Remove, RemoveKind, Rename, Replace, SHOWN_LINES, Subdirectories, Write, Written,
};
pub use path::{PathKind, Resolve, Workspace};
pub use relay::{Open, StreamOutput};
pub(crate) use search::MATCH_CONTEXT_BYTES;
pub use search::{
    Case, Excerpt, Glob, MatchLine, REGEX_SIZE_LIMIT, Search, SearchEvent, SkipReason, Skipped,
    excerpt, line_matcher,
};

use std::{future::Future, io, pin::Pin};

use serde::{Serialize, de::DeserializeOwned};
use skyhook_base::path::TargetPath;
use tokio::io::AsyncRead;

/// The most bytes one input chunk of a stream carries, each sent as one frame; an
/// event carries about as many, and so do the events one frame gathers.
pub const CHUNK_BYTES: usize = 32 * 1024;

/// What a target answers: the operation's own result, inside whether the
/// target could be reached and answer at all.
pub type Answer<T, E, U> = Result<Result<T, E>, U>;

/// What an operation that emits no events, or cannot fail, has none of.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub enum Never {}

/// One tool's data-plane work on a target: a request, the events it streams back,
/// and the facts it ends with.
pub trait Operation: Serialize + DeserializeOwned + Send + Sized + 'static {
    /// What performs it: any machine, as a [`Local`](crate::local::Local), or what
    /// only some machines serve as.
    type On: Clone + Send + Sync + 'static;
    type Event: Serialize + DeserializeOwned + Send + 'static;
    type End: Serialize + DeserializeOwned + Send + 'static;
    type Error: Serialize + DeserializeOwned + Send + 'static;

    /// Bytes the host streams to the target while the operation runs, if it takes any.
    fn input(&mut self) -> Option<&mut Input> {
        None
    }

    /// The paths the operation acts on, in the order its tool's path arguments name
    /// them, for a contained call to replace with their resolutions.
    fn paths(&mut self) -> Vec<&mut TargetPath> {
        Vec::new()
    }

    /// Whether an end answers this request: any end of the operation, unless the request
    /// asks a batch, whose end holds one answer for each item asked. A peer's end that
    /// does not is no answer of it.
    fn answers(&self) -> impl Fn(&Self::End) -> bool + Send + 'static {
        |_: &Self::End| true
    }

    /// Perform the operation on this machine.
    fn perform(
        self,
        on: &Self::On,
        events: Events<Self::Event>,
    ) -> impl Future<Output = Result<Self::End, Self::Error>> + Send;
}

/// Where an operation sends the events it streams. A closed receiver means
/// nobody waits for them any more; the operation is about to be dropped.
pub struct Events<E>(tokio::sync::mpsc::Sender<E>);

impl<E: Send> Events<E> {
    pub fn new(sender: tokio::sync::mpsc::Sender<E>) -> Self {
        Self(sender)
    }

    pub async fn send(&self, event: E) -> io::Result<()> {
        (self.0.send(event).await).map_err(|_| io::ErrorKind::BrokenPipe.into())
    }

    /// Send `event` unless those before it still wait to be taken: whether it was
    /// sent. Nothing waits for its reader.
    pub(crate) fn offer(&self, event: E) -> bool {
        self.0.try_send(event).is_ok()
    }

    /// Whether nobody waits for events any more, so the operation should stop.
    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }

    /// [`send`](Self::send) from a blocking thread.
    pub(crate) fn send_blocking(&self, event: E) -> io::Result<()> {
        (self.0.blocking_send(event)).map_err(|_| io::ErrorKind::BrokenPipe.into())
    }
}

impl<E> Clone for Events<E> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

/// Bytes streamed from the host into a running operation. Decoded from the wire it
/// is empty until the connection attaches the stream its frames carry.
pub struct Input(std::sync::Mutex<Pin<Box<dyn AsyncRead + Send>>>);

impl Input {
    pub fn new(reader: impl AsyncRead + Send + 'static) -> Self {
        Self(std::sync::Mutex::new(Box::pin(reader)))
    }

    pub fn into_reader(self) -> Pin<Box<dyn AsyncRead + Send>> {
        (self.0.into_inner()).unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Default for Input {
    fn default() -> Self {
        Self::new(tokio::io::empty())
    }
}

impl std::fmt::Debug for Input {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Input")
    }
}

/// The bytes of an [`Input`] never travel inside the request that carries it.
pub mod input {
    pub fn serialize<S: serde::Serializer>(_: &super::Input, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_unit()
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<super::Input, D::Error> {
        <() as serde::Deserialize>::deserialize(d)?;
        Ok(super::Input::default())
    }
}

/// How a running operation ends, once it does.
type Ending<O, U> =
    Pin<Box<dyn Future<Output = Answer<<O as Operation>::End, <O as Operation>::Error, U>> + Send>>;

/// A running operation: its events in order, then its end. Dropping it before
/// its end cancels the operation.
pub struct Running<O: Operation, U> {
    events: tokio::sync::mpsc::Receiver<O::Event>,
    end: Ending<O, U>,
    _cancel: Box<dyn Send + Sync>,
}

impl<O: Operation, U> Running<O, U> {
    pub fn new(
        events: tokio::sync::mpsc::Receiver<O::Event>,
        end: impl Future<Output = Answer<O::End, O::Error, U>> + Send + 'static,
        cancel: impl Send + Sync + 'static,
    ) -> Self {
        Self {
            events,
            end: Box::pin(end),
            _cancel: Box::new(cancel),
        }
    }

    /// The next event, or none once the operation emits no more.
    pub async fn event(&mut self) -> Option<O::Event> {
        self.events.recv().await
    }

    /// Each batch consists of the events waiting together, at least one.
    pub fn batches(&mut self) -> impl futures_util::Stream<Item = Vec<O::Event>> + Unpin {
        futures_util::stream::poll_fn(|cx| {
            let mut events = Vec::new();
            self.events
                .poll_recv_many(cx, &mut events, usize::MAX)
                .map(|count| (count != 0).then_some(events))
        })
    }

    /// How the operation ended, once its events are taken.
    pub async fn end(mut self) -> Answer<O::End, O::Error, U> {
        while self.events.recv().await.is_some() {}
        self.end.await
    }

    /// This operation as a target whose unreachable failures are `V`'s.
    pub fn widen<V: From<U> + 'static>(self) -> Running<O, V>
    where
        U: 'static,
    {
        let end = self.end;
        Running {
            events: self.events,
            end: Box::pin(async move { end.await.map_err(V::from) }),
            _cancel: self._cancel,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::StreamSpill;
    use crate::fs::spill::SpillName;

    /// A full read window must leave the consumer's blocking thread free. Even
    /// with that thread occupied, dropping the read must release its producer.
    #[test]
    fn local_reads_count_towards_connection_work() {
        use crate::{
            local::{EVENTS, Local},
            target::Target as _,
            tests::bounded,
        };
        use skyhook_base::path::TargetPath;
        use tokio::sync::oneshot;

        async fn full(running: &super::Running<super::Read, !>) {
            while running.events.len() < EVENTS {
                tokio::task::yield_now().await;
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let local = Local::new(root.path().to_owned());
        let path = root.path().join("source");
        std::fs::File::create(&path)
            .unwrap()
            .set_len((2 * EVENTS * super::CHUNK_BYTES) as u64)
            .unwrap();
        let read = super::Read {
            path: TargetPath::new(path.to_str().unwrap()),
            workspace: TargetPath::new(root.path().to_str().unwrap()),
            mode: super::ReadMode::File(Default::default()),
        };
        runtime.block_on(bounded(async {
            let Ok(mut running) = local.run(read).await;
            full(&running).await;
            let (started, busy) = oneshot::channel();
            let (release, held) = oneshot::channel::<()>();
            let consumer = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                held.blocking_recv()
            });
            busy.await.unwrap();
            std::assert_matches!(running.event().await, Some(super::ReadEvent::Opened { .. }));
            full(&running).await;
            let finished = local.work().finished();
            tokio::pin!(finished);
            assert!(futures_util::poll!(&mut finished).is_pending());
            drop(running);
            finished.await;
            release.send(()).unwrap();
            consumer.await.unwrap().unwrap();
        }));
    }

    /// Streams sent whole, however long.
    pub(crate) fn never_spilled() -> StreamSpill {
        StreamSpill {
            inline: u64::MAX,
            tail: 0,
            live: std::time::Duration::ZERO,
            stdout: SpillName::unique(&"test", "stdout"),
            stderr: SpillName::unique(&"test", "stderr"),
        }
    }
}
