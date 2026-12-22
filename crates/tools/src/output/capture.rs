//! Captures a call's fields stream into, in order and with backpressure, the producers
//! that write them, and the output a producer finishes with.

use std::{
    io::{self, Write},
    num::NonZeroU64,
    sync::{Arc, Mutex, PoisonError},
};

use serde::Serialize;
use serde_json::Value;
use skyhook_media::{BlobRef, Image, ImageRef};
use skyhook_worker::op::{CHUNK_BYTES, SpilledStream};

use super::{CaptureKind, FieldPointer, Presented, StreamEnd, TextCaptureField};

/// Producer completion selects an output.
#[derive(Clone, Debug)]
pub struct FinishedOutput {
    id: CaptureId,
    file: Option<SpilledStream>,
}

impl FinishedOutput {
    pub fn id(&self) -> CaptureId {
        self.id
    }

    /// The file that holds all of the capture's bytes, when it holds only their first.
    pub fn file(&self) -> Option<&SpilledStream> {
        self.file.as_ref()
    }

    pub fn into_file(self) -> Option<SpilledStream> {
        self.file
    }

    /// This capture as the first bytes of `file`.
    #[must_use]
    pub fn in_file(mut self, file: SpilledStream) -> Self {
        self.file = Some(file);
        self
    }
}

/// A handler's value and the evidence its producer owns: the captures `C` its
/// fields stream into, its images, whether its streams ran to their end, and the
/// presentations its fields carry beyond those its schema declares.
#[derive(Clone, Debug)]
pub struct Output<C> {
    pub value: Value,
    pub images: Vec<ImageRef>,
    pub captures: Vec<C>,
    pub streams: StreamEnd,
    pub presented: Presented,
    /// The files it reports that its target created in its spill directory.
    pub spilled: Vec<skyhook_worker::fs::spill::SpillFile>,
}

impl<C> Default for Output<C> {
    fn default() -> Self {
        Self::new(Value::Null)
    }
}

/// Local production, before the session host imports its captures.
pub type ProducedOutput = Output<FinishedOutput>;

impl<C> Output<C> {
    /// A native value serialized as the output.
    pub fn serialized(value: impl Serialize) -> Result<Self, serde_json::Error> {
        serde_json::to_value(value).map(Self::new)
    }

    #[must_use]
    pub const fn new(value: Value) -> Self {
        Self {
            value,
            images: Vec::new(),
            captures: Vec::new(),
            streams: StreamEnd::Finished,
            presented: Presented::new(),
            spilled: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_captures(mut self, captures: Vec<C>) -> Self {
        self.captures = captures;
        self
    }

    #[must_use]
    pub fn with_images(mut self, images: Vec<ImageRef>) -> Self {
        self.images = images;
        self
    }

    #[must_use]
    pub fn with_presented(mut self, presented: Presented) -> Self {
        self.presented = presented;
        self
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Abandon {
    Retain,
    Discard,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CaptureId(NonZeroU64);

impl CaptureId {
    pub const FIRST: Self = Self(NonZeroU64::MIN);

    pub(crate) fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

#[derive(Debug)]
pub enum CaptureEvent {
    Open {
        id: CaptureId,
        field: FieldPointer,
        kind: CaptureKind,
    },
    Write {
        id: CaptureId,
        data: Vec<u8>,
    },
    /// The latest of a stream whose target keeps what follows the bytes written here:
    /// what it counted of the stream so far, and its last bytes. Each replaces the
    /// one before.
    Latest {
        id: CaptureId,
        tail: skyhook_worker::op::LiveTail,
    },
    Discard {
        id: CaptureId,
    },
    Finish {
        id: CaptureId,
    },
}

#[derive(Debug)]
pub enum OutputEvent {
    Capture(CaptureEvent),
    Image { file: Option<String>, image: Image },
}

pub enum Abandonment {
    /// The sink is writing it already; settling waits for the write.
    Writing(tokio::task::JoinHandle<()>),
    /// Settling writes it.
    Deferred(OutputEvent),
}

/// Sends in order, applying backpressure before accepting the next event.
pub trait OutputSink: Send + Sync {
    fn send(&self, event: OutputEvent) -> io::Result<()>;

    /// Return the reference the sink stores. Event-only sinks leave computing
    /// it to the producer.
    fn store_image(&self, file: Option<String>, image: Image) -> io::Result<ImageRef> {
        let reference = ImageRef {
            file: file.clone(),
            format: image.format(),
            blob: BlobRef::of(image.bytes()),
        };
        self.send(OutputEvent::Image { file, image })?;
        Ok(reference)
    }

    /// Handle cleanup once, or return ownership for the settlement barrier.
    fn abandon(self: Arc<Self>, event: OutputEvent) -> Abandonment {
        Abandonment::Deferred(event)
    }
}

#[derive(Clone)]
pub struct OutputContext {
    inner: Arc<Emitter>,
}

struct Emitter {
    sink: Arc<dyn OutputSink>,
    state: Mutex<EmitterState>,
    changed: tokio::sync::Notify,
    settling: Arc<tokio::sync::Mutex<()>>,
}

impl Emitter {
    fn state(&self) -> std::sync::MutexGuard<'_, EmitterState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct EmitterState {
    next: CaptureId,
    active: usize,
    abandoned: Vec<OutputEvent>,
    /// Abandoned output its sink is writing.
    writing: Vec<tokio::task::JoinHandle<()>>,
}

impl OutputContext {
    pub fn new(sink: Arc<dyn OutputSink>) -> Self {
        Self {
            inner: Arc::new(Emitter {
                sink,
                state: Mutex::new(EmitterState {
                    next: CaptureId::FIRST,
                    active: 0,
                    abandoned: Vec::new(),
                    writing: Vec::new(),
                }),
                changed: tokio::sync::Notify::new(),
                settling: Arc::new(tokio::sync::Mutex::new(())),
            }),
        }
    }

    pub async fn pending_stream_capture(
        &self,
        field: FieldPointer,
        kind: CaptureKind,
    ) -> io::Result<PendingOutput> {
        blocking(self.reserve(field, kind, Abandon::Retain)).await
    }

    pub fn pending_stream_capture_blocking(
        &self,
        field: FieldPointer,
        kind: CaptureKind,
    ) -> io::Result<PendingOutput> {
        let open = self.reserve(field, kind, Abandon::Retain);
        open()
    }

    pub async fn text_capture(&self, field: TextCaptureField) -> io::Result<PendingOutput> {
        blocking(self.reserve(field.pointer(), CaptureKind::Text, Abandon::Discard)).await
    }

    fn reserve(
        &self,
        field: FieldPointer,
        kind: CaptureKind,
        abandon: Abandon,
    ) -> impl FnOnce() -> io::Result<PendingOutput> + use<> {
        let (activity, id) = {
            let mut state = self.inner.state();
            let id = state.next;
            state.next = id.next();
            (self.activity(&mut state), id)
        };
        move || {
            activity.send(CaptureEvent::Open { id, field, kind })?;
            Ok(PendingOutput {
                writer: OutputWriter {
                    activity,
                    id,
                    abandon,
                    written: false,
                    buffer: Vec::new(),
                    state: ProducerState::Writing,
                },
            })
        }
    }

    /// Register before handing work off, so settlement includes it even if
    /// the caller stops waiting for the blocking pool.
    fn activity(&self, state: &mut EmitterState) -> Activity {
        state.active += 1;
        Activity {
            inner: self.inner.clone(),
        }
    }

    /// Drain accepted operations and abandoned output before publishing a terminal result.
    pub async fn settle(&self) -> io::Result<()> {
        let settling = self.inner.settling.clone().lock_owned().await;
        let (writing, abandoned) = loop {
            let changed = self.inner.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut state = self.inner.state();
                if state.active == 0 {
                    let writing = std::mem::take(&mut state.writing);
                    break (writing, std::mem::take(&mut state.abandoned));
                }
            }
            changed.await;
        };
        for written in writing {
            written.await.map_err(io::Error::other)?;
        }
        if abandoned.is_empty() {
            return Ok(());
        }
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let _settling = settling;
            for event in abandoned {
                inner.sink.send(event)?;
            }
            Ok(())
        })
        .await
        .map_err(io::Error::other)?
    }

    pub async fn store_image(&self, file: Option<String>, image: Image) -> io::Result<ImageRef> {
        let activity = self.activity(&mut self.inner.state());
        tokio::task::spawn_blocking(move || activity.inner.sink.store_image(file, image))
            .await
            .map_err(io::Error::other)?
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    skyhook_base::spawn_blocking(work)
        .await
        .map_err(io::Error::other)?
}

struct Activity {
    inner: Arc<Emitter>,
}

impl Activity {
    fn send(&self, event: CaptureEvent) -> io::Result<()> {
        self.inner.sink.send(OutputEvent::Capture(event))
    }

    fn abandon(&self, event: CaptureEvent) {
        let inner = &self.inner;
        let abandonment = Arc::clone(&inner.sink).abandon(OutputEvent::Capture(event));
        let mut state = inner.state();
        match abandonment {
            Abandonment::Writing(written) => {
                state.writing.retain(|written| !written.is_finished());
                state.writing.push(written);
            }
            Abandonment::Deferred(event) => state.abandoned.push(event),
        }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.inner.state().active -= 1;
        self.inner.changed.notify_waiters();
    }
}

pub struct PendingOutput {
    writer: OutputWriter,
}

impl PendingOutput {
    pub fn open(self) -> OutputWriter {
        self.writer
    }

    pub fn open_async(self) -> AsyncOutput {
        AsyncOutput {
            writer: Arc::new(tokio::sync::Mutex::new(self.writer)),
        }
    }
}

enum ProducerState {
    Writing,
    Failed(io::ErrorKind),
    Closed,
}

/// Buffered append-only output with consuming finalization.
pub struct OutputWriter {
    activity: Activity,
    id: CaptureId,
    abandon: Abandon,
    written: bool,
    buffer: Vec<u8>,
    state: ProducerState,
}

impl OutputWriter {
    fn healthy(&self) -> io::Result<()> {
        match self.state {
            ProducerState::Writing => Ok(()),
            ProducerState::Failed(kind) => Err(io::Error::new(
                kind,
                "capture cannot finish after an IO error",
            )),
            ProducerState::Closed => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "capture is finished",
            )),
        }
    }

    fn send(&mut self, event: CaptureEvent) -> io::Result<()> {
        self.activity.send(event).inspect_err(|error| {
            self.state = ProducerState::Failed(error.kind());
        })
    }

    fn send_chunk(&mut self, data: Vec<u8>) -> io::Result<()> {
        self.healthy()?;
        if data.is_empty() {
            return Ok(());
        }
        self.send(CaptureEvent::Write { id: self.id, data })?;
        self.written = true;
        Ok(())
    }

    pub fn write_text(&mut self, text: &str) -> io::Result<()> {
        self.write_all(text.as_bytes())?;
        self.flush()
    }

    fn close(&mut self) -> io::Result<FinishedOutput> {
        self.flush()?;
        let id = self.id;
        self.send(CaptureEvent::Finish { id })?;
        self.state = ProducerState::Closed;
        Ok(FinishedOutput { id, file: None })
    }

    pub fn finish(mut self) -> io::Result<FinishedOutput> {
        self.close()
    }

    pub fn close_nonempty(&mut self) -> io::Result<Option<FinishedOutput>> {
        if self.written || !self.buffer.is_empty() {
            return self.close().map(Some);
        }
        self.healthy()?;
        self.state = ProducerState::Closed;
        self.activity.send(CaptureEvent::Discard { id: self.id })?;
        Ok(None)
    }
}

impl Drop for OutputWriter {
    fn drop(&mut self) {
        let id = self.id;
        let event = match (&self.state, self.abandon) {
            (ProducerState::Closed, _) => return,
            (_, Abandon::Discard) => CaptureEvent::Discard { id },
            (ProducerState::Writing, Abandon::Retain) if !self.buffer.is_empty() => {
                CaptureEvent::Write {
                    id,
                    data: std::mem::take(&mut self.buffer),
                }
            }
            _ => return,
        };
        self.activity.abandon(event);
    }
}

impl Write for OutputWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.healthy()?;
        let count = bytes.len().min(CHUNK_BYTES - self.buffer.len());
        self.buffer.extend_from_slice(&bytes[..count]);
        if self.buffer.len() == CHUNK_BYTES {
            self.flush()?;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        let data = std::mem::take(&mut self.buffer);
        self.send_chunk(data)
    }
}

/// Accepted writes complete in order even when their awaiting future is dropped.
pub struct AsyncOutput {
    writer: Arc<tokio::sync::Mutex<OutputWriter>>,
}

impl AsyncOutput {
    async fn run<R: Send + 'static>(
        &mut self,
        operation: impl FnOnce(&mut OutputWriter) -> io::Result<R> + Send + 'static,
    ) -> io::Result<R> {
        // The blocking worker owns the turn. A cancelled waiter cannot let a
        // later write pass it or drop the writer while its sink is blocked.
        let mut writer = self.writer.clone().lock_owned().await;
        blocking(move || operation(&mut writer)).await
    }

    /// Tell the sink the latest of the stream this capture holds the first bytes of,
    /// after the writes accepted before it.
    pub(crate) async fn latest(&mut self, tail: skyhook_worker::op::LiveTail) -> io::Result<()> {
        self.run(move |writer| {
            writer.healthy()?;
            writer.send(CaptureEvent::Latest {
                id: writer.id,
                tail,
            })
        })
        .await
    }

    pub async fn write_text(&mut self, text: impl Into<String>) -> io::Result<()> {
        let text = text.into();
        self.run(move |writer| {
            if text.len() <= CHUNK_BYTES {
                writer.send_chunk(text.into_bytes())
            } else {
                writer.write_text(&text)
            }
        })
        .await
    }

    pub async fn finish_nonempty(mut self) -> io::Result<Option<FinishedOutput>> {
        self.run(OutputWriter::close_nonempty).await
    }

    /// Publish the capture, even when nothing was written.
    pub async fn finish(mut self) -> io::Result<FinishedOutput> {
        self.run(OutputWriter::close).await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tests::bounded;
    use std::{
        future::poll_fn,
        sync::atomic::{AtomicUsize, Ordering},
        task::Poll,
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum CaptureStage {
        Open,
        Write,
        Finish,
    }

    impl CaptureStage {
        fn matches(self, event: &OutputEvent) -> bool {
            matches!(
                (self, event),
                (Self::Open, OutputEvent::Capture(CaptureEvent::Open { .. }))
                    | (
                        Self::Write,
                        OutputEvent::Capture(CaptureEvent::Write { .. })
                    )
                    | (
                        Self::Finish,
                        OutputEvent::Capture(CaptureEvent::Finish { .. })
                    )
            )
        }
    }

    /// Forward events until the selected stage has occurred `skip` times, then fail
    /// that stage. An error factory preserves native OS codes or custom opaque detail
    /// so each consumer can assert its own handling without duplicating a sink.
    pub(crate) struct FailingCapture {
        sink: Arc<dyn OutputSink>,
        stage: CaptureStage,
        skip: usize,
        matches: AtomicUsize,
        error: Box<dyn Fn() -> io::Error + Send + Sync>,
    }

    impl FailingCapture {
        pub(crate) fn new(
            sink: Arc<dyn OutputSink>,
            stage: CaptureStage,
            skip: usize,
            error: impl Fn() -> io::Error + Send + Sync + 'static,
        ) -> Self {
            Self {
                sink,
                stage,
                skip,
                matches: AtomicUsize::new(0),
                error: Box::new(error),
            }
        }
    }

    impl OutputSink for FailingCapture {
        fn send(&self, event: OutputEvent) -> io::Result<()> {
            if self.stage.matches(&event)
                && self.matches.fetch_add(1, Ordering::SeqCst) >= self.skip
            {
                return Err((self.error)());
            }
            self.sink.send(event)
        }
    }

    struct ChannelSink(tokio::sync::mpsc::Sender<OutputEvent>);

    impl OutputSink for ChannelSink {
        fn send(&self, event: OutputEvent) -> io::Result<()> {
            self.0.blocking_send(event).map_err(io::Error::other)
        }
    }

    async fn poll_once(future: impl Future) {
        tokio::pin!(future);
        poll_fn(|context| {
            let _ = future.as_mut().poll(context);
            Poll::Ready(())
        })
        .await;
    }

    #[tokio::test]
    async fn settlement_orders_cancelled_writes_and_runtime_thread_abandonment() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let context = OutputContext::new(Arc::new(ChannelSink(sender.clone())));
        for (interrupted, text) in [
            (false, "partial".to_owned()),
            (true, "x".repeat(CHUNK_BYTES)),
            (true, "€".repeat(CHUNK_BYTES + 1)),
        ] {
            let pending = context
                .text_capture(TextCaptureField::Stdout)
                .await
                .unwrap();
            let Some(OutputEvent::Capture(CaptureEvent::Open { id, .. })) =
                bounded(receiver.recv()).await
            else {
                panic!("missing open")
            };
            if interrupted {
                let mut writer = pending.open_async();
                poll_once(writer.write_text(text.clone())).await;
                bounded(async {
                    while sender.capacity() != 0 {
                        tokio::task::yield_now().await;
                    }
                })
                .await;
                drop(writer);
            } else {
                let text = text.clone();
                let writer = tokio::task::spawn_blocking(move || {
                    let mut writer = pending.open();
                    writer.write_text(&text).unwrap();
                    writer
                })
                .await
                .unwrap();
                // No background owner remains. Drop runs on the runtime while the sink is full.
                drop(writer);
            }
            let context = context.clone();
            let settling = tokio::spawn(async move { context.settle().await });
            let mut chunks = text.as_bytes().chunks(CHUNK_BYTES);
            loop {
                match bounded(receiver.recv()).await.unwrap() {
                    OutputEvent::Capture(CaptureEvent::Write { id: written, data }) => {
                        assert_eq!(written, id);
                        assert_eq!(Some(data.as_slice()), chunks.next());
                    }
                    OutputEvent::Capture(CaptureEvent::Discard { id: discarded }) => {
                        assert_eq!(discarded, id);
                        break;
                    }
                    event => panic!("unexpected event: {event:?}"),
                }
            }
            bounded(settling).await.unwrap().unwrap();
            assert!(chunks.next().is_none());
            assert!(receiver.try_recv().is_err());
        }

        poll_once(context.text_capture(TextCaptureField::Content)).await;
        let image = crate::tests::png(b"source").await;
        poll_once(context.store_image(None, image.clone())).await;
        let settling = tokio::spawn(async move { context.settle().await });
        let mut opened = None;
        let mut discarded = None;
        let mut imported = None;
        for _ in 0..3 {
            match bounded(receiver.recv()).await.unwrap() {
                OutputEvent::Capture(CaptureEvent::Open { id, .. }) => opened = Some(id),
                OutputEvent::Capture(CaptureEvent::Discard { id }) => discarded = Some(id),
                OutputEvent::Image { image, .. } => imported = Some(image),
                event => panic!("unexpected event: {event:?}"),
            }
        }
        bounded(settling).await.unwrap().unwrap();
        assert!(opened.is_some());
        assert_eq!(opened, discarded);
        assert_eq!(imported, Some(image));
    }

    /// The latest of a stream reaches a sink that makes its sender wait, after the
    /// writes accepted before it.
    #[tokio::test]
    async fn the_latest_of_a_stream_follows_its_writes_into_a_waiting_sink() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let context = OutputContext::new(Arc::new(ChannelSink(sender)));
        let extent = skyhook_worker::op::Extent::default().after(b"first and latest");
        let told = async {
            let pending = context.text_capture(TextCaptureField::Stdout).await?;
            let mut writer = pending.open_async();
            writer.write_text("first").await?;
            writer
                .latest(skyhook_worker::op::LiveTail {
                    extent,
                    offset: extent.bytes - 6,
                    text: "latest".into(),
                })
                .await
        };
        let taken = async {
            let mut events = Vec::new();
            for _ in 0..3 {
                events.push(receiver.recv().await.unwrap());
            }
            events
        };
        let (told, events) = bounded(async { tokio::join!(told, taken) }).await;
        told.unwrap();
        use CaptureEvent::{Latest, Open, Write};
        let [
            OutputEvent::Capture(Open { .. }),
            OutputEvent::Capture(Write { data, .. }),
            OutputEvent::Capture(Latest { tail, .. }),
        ] = &events[..]
        else {
            panic!("an open, a write and the latest: {events:?}")
        };
        assert_eq!((&data[..], tail.extent), (&b"first"[..], extent));
    }
}
