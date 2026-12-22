//! Host capture storage and publication receipts.
use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex, PoisonError},
};

use super::{CaptureKind, Output};
use crate::{
    job::JobManager,
    session::{CaptureExtent, SessionStore},
    tool::ToolOutput,
};
use skyhook_base::{job::JobId, path::TargetPath};
use skyhook_tools::output::{
    Abandonment, CaptureEvent, CaptureId, FieldPointer, FinishedOutput, OutputContext, OutputEvent,
    OutputSink, ProducedOutput,
};
use skyhook_worker::fs::spill::SpillError;

/// Only successful consuming finalization constructs this evidence. Finalizing a
/// writer is not publication: discovery reports completion only after the
/// terminal document references this capture.
#[derive(Clone, Debug)]
pub struct CompletedCapture {
    pub(in crate::job::output) capture: i64,
    pub(in crate::job::output) field: FieldPointer,
    session: skyhook_display::identity::SessionId,
    content: Option<Content>,
    spill: Option<(TargetPath, u64)>,
    /// The file on the job's target that holds all of what this holds the first of.
    pub(in crate::job::output) file: Option<skyhook_worker::op::SpilledStream>,
}

/// Facts about the bytes accepted by the session, not the producer's claim.
#[derive(Clone, Copy, Debug)]
pub(in crate::job::output) enum Content {
    Text { possible_json: bool },
    Json { first: u8, validated: bool },
}

impl CompletedCapture {
    pub(in crate::job::output) fn bound(&self, output: &Output, registered: Option<&i64>) -> bool {
        self.session == output.session && registered == Some(&self.capture)
    }

    pub(in crate::job::output) fn content(&self) -> Option<Content> {
        let content = self.content?;
        if let Some((path, bytes)) = &self.spill {
            // A receipt does not keep the spill alive. Use the same guarded
            // open as a capture reader, without fetching its bytes again.
            let file = skyhook_worker::fs::open_regular_blocking(path.native(), u64::MAX).ok()?;
            if file.metadata().ok()?.len() < *bytes {
                return None;
            }
        }
        Some(content)
    }
}

/// At most one incomplete code point crosses a write boundary. A definite
/// error is permanent, but never fails the write: the capture stays available
/// as incomplete output.
#[derive(Default)]
struct Text {
    tail: [u8; 4],
    len: usize,
}

impl Text {
    fn append(mut self, mut bytes: &[u8]) -> Option<Self> {
        while self.len != 0 {
            let Some((&next, rest)) = bytes.split_first() else {
                return Some(self);
            };
            bytes = rest;
            self.tail[self.len] = next;
            self.len += 1;
            match std::str::from_utf8(&self.tail[..self.len]) {
                Ok(_) => self.len = 0,
                Err(error) if error.error_len().is_some() => return None,
                Err(_) => {}
            }
        }
        if let Err(error) = std::str::from_utf8(bytes) {
            if error.error_len().is_some() {
                return None;
            }
            let tail = &bytes[error.valid_up_to()..];
            self.tail[..tail.len()].copy_from_slice(tail);
            self.len = tail.len();
        }
        Some(self)
    }
}

enum Validation {
    Text(Option<Text>),
    Json { validated: bool },
}

fn database(error: crate::db::DbError) -> io::Error {
    io::Error::other(error)
}

pub(crate) struct StoredCapture {
    output: Output,
    capture: i64,
    field: FieldPointer,
    validation: Validation,
    first: Option<u8>,
    extent: CaptureExtent,
    /// The file that holds it, once it passed the saved-field limit.
    spilled: Option<(std::fs::File, TargetPath)>,
}

impl StoredCapture {
    pub(crate) fn reserve(
        output: &Output,
        field: &FieldPointer,
        kind: CaptureKind,
    ) -> io::Result<Self> {
        let capture = output
            .db
            .create_capture(output.run(), field, kind)
            .map_err(database)?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::AlreadyExists, "capture field is reserved")
            })?;
        Ok(Self {
            output: output.clone(),
            capture,
            field: field.clone(),
            validation: match kind {
                CaptureKind::Text => Validation::Text(Some(Text::default())),
                CaptureKind::Json => Validation::Json { validated: false },
            },
            first: None,
            extent: CaptureExtent::default(),
            spilled: None,
        })
    }

    /// Move the capture's rows to a new file in the session host's spill directory.
    fn spill(&mut self) -> io::Result<()> {
        let (capture, extent) = (self.capture, self.extent);
        let (mut file, path) = self.output.spill_file(capture)?;
        let moved = (self.output.db).spill_capture(capture, extent, (&mut file, &path));
        if let Err(error) = moved {
            let _ = std::fs::remove_file(path.as_str());
            return Err(error);
        }
        self.spilled = Some((file, path));
        Ok(())
    }

    fn changed(&self) {
        self.output.changes.changed(self.output.run());
    }

    /// The latest of the stream the capture holds the first bytes of, as its target
    /// told it: kept in memory, where each replaces the one before.
    fn latest(&mut self, tail: skyhook_worker::op::LiveTail) {
        (self.output.changes).latest(self.capture, Some(Arc::new(tail)));
        self.changed();
    }

    pub(crate) fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.spilled.is_none()
            && self.extent.bytes + bytes.len() as u64 > self.output.spill.bytes
        {
            self.spill()?;
        }
        let (db, capture) = (&self.output.db, self.capture);
        self.extent = match &mut self.spilled {
            Some((file, _)) => {
                let after = self.extent.after(bytes);
                io::Write::write_all(file, bytes).map_err(SpillError::At)?;
                db.extend_spill(capture, after).map_err(database)?;
                after
            }
            None => (db.append_capture(capture, self.extent, bytes)).map_err(database)?,
        };
        if self.first.is_none() {
            self.first = bytes
                .iter()
                .copied()
                .find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
        }
        match &mut self.validation {
            Validation::Text(text) => *text = text.take().and_then(|text| text.append(bytes)),
            // A complete container often fits in a single write. Another write
            // invalidates that proof; finish checks split values as a stream.
            Validation::Json { validated } => {
                *validated = self.extent.bytes == bytes.len() as u64
                    && matches!(self.first, Some(b'[' | b'{'))
                    && matches!(bytes.trim_ascii_end().last(), Some(b']' | b'}'))
                    && serde_json::from_slice::<serde::de::IgnoredAny>(bytes).is_ok();
            }
        }
        self.changed();
        Ok(())
    }

    pub(crate) fn finish(&self) -> io::Result<CompletedCapture> {
        let spill = if let Some((file, path)) = &self.spilled {
            file.sync_data().map_err(SpillError::At)?;
            Some((path.clone(), self.extent.bytes))
        } else {
            None
        };
        let content = match &self.validation {
            Validation::Text(Some(text)) if text.len == 0 => Some(Content::Text {
                possible_json: matches!(self.first, Some(b'{' | b'[')),
            }),
            Validation::Text(_) => None,
            Validation::Json { validated } => self.first.map(|first| Content::Json {
                first,
                validated: *validated,
            }),
        };
        Ok(CompletedCapture {
            capture: self.capture,
            field: self.field.clone(),
            session: self.output.session,
            content,
            spill,
            file: None,
        })
    }

    /// A discarded capture takes the file it was moved to with it.
    fn discard(&mut self) -> io::Result<()> {
        let spilled = self.output.db.delete_capture(self.capture);
        if let Some(path) = spilled.map_err(database)? {
            let _ = std::fs::remove_file(path);
        }
        self.changed();
        Ok(())
    }
}

/// What a capture's target last told of its stream goes with its writer: finished,
/// its job records what the target kept.
impl Drop for StoredCapture {
    fn drop(&mut self) {
        self.output.changes.latest(self.capture, None);
    }
}

/// Imports locally produced output without exposing persistence to its producer.
pub(crate) struct HostOutput {
    context: OutputContext,
    collector: Arc<CaptureCollector>,
}

struct CaptureCollector {
    output: Output,
    store: SessionStore,
    supervisor: crate::job::Supervisor,
    runtime: tokio::runtime::Handle,
    captures: Mutex<HashMap<CaptureId, CollectedCapture>>,
}

enum CollectedCapture {
    Writing(StoredCapture),
    Finished(CompletedCapture),
}

/// The open capture `id` names.
fn writing(
    captures: &mut HashMap<CaptureId, CollectedCapture>,
    id: CaptureId,
) -> io::Result<&mut StoredCapture> {
    match captures.get_mut(&id) {
        Some(CollectedCapture::Writing(target)) => Ok(target),
        _ => Err(io::Error::other("capture is not open")),
    }
}

impl HostOutput {
    pub(crate) async fn new(jobs: &JobManager, job: JobId) -> Self {
        let collector = Arc::new(CaptureCollector {
            output: jobs.output(job).await,
            store: jobs.store().clone(),
            supervisor: jobs.supervisor().clone(),
            runtime: tokio::runtime::Handle::current(),
            captures: Mutex::new(HashMap::new()),
        });
        Self {
            context: OutputContext::new(collector.clone()),
            collector,
        }
    }

    pub(crate) fn context(&self) -> OutputContext {
        self.context.clone()
    }

    /// Resolve the producer's receipts to this run's stored captures.
    pub(crate) fn selected(
        &self,
        finished: impl IntoIterator<Item = FinishedOutput>,
    ) -> io::Result<Vec<CompletedCapture>> {
        let mut captures = self
            .collector
            .captures
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        finished
            .into_iter()
            .map(|selected| {
                let Some(CollectedCapture::Finished(mut capture)) = captures.remove(&selected.id())
                else {
                    return Err(io::Error::other("selected capture is not finished"));
                };
                capture.file = selected.into_file();
                Ok(capture)
            })
            .collect()
    }

    fn finish(&self, output: ProducedOutput) -> io::Result<ToolOutput> {
        let captures = self.selected(output.captures)?;
        let mut imported = ToolOutput::new(output.value)
            .with_captures(captures)
            .with_images(output.images)
            .with_presented(output.presented);
        imported.streams = output.streams;
        Ok(imported)
    }

    /// [`finish`](Self::finish) what a call produced on the machine its connection
    /// reached along `route`, none for the session host. The files that machine keeps
    /// of the output are recorded as on that route, and the spill files it reports
    /// creating as the session's own, before the output is the job's.
    pub(crate) async fn finish_on(
        &self,
        route: &skyhook_config::target::Revisions,
        mut output: ProducedOutput,
    ) -> io::Result<ToolOutput> {
        let spilled = std::mem::take(&mut output.spilled);
        let imported = self.finish(output)?;
        let routed = |capture: &CompletedCapture| capture.file.is_some() && !route.is_empty();
        if !spilled.is_empty() || imported.captures.iter().any(routed) {
            let (store, run) = (&self.collector.store, self.collector.output.run());
            let kept = store.keep(run, route.clone(), spilled).await;
            kept.map_err(io::Error::other)?;
        }
        Ok(imported)
    }
}

impl OutputSink for CaptureCollector {
    /// Write what a producer abandoned even when execution is forcibly dropped, on
    /// the blocking pool, as a producer can be dropped on an async worker; the
    /// session waits for it before it closes.
    fn abandon(self: Arc<Self>, event: OutputEvent) -> Abandonment {
        let (supervisor, runtime) = (self.supervisor.clone(), self.runtime.clone());
        let write = move || drop(self.send(event));
        Abandonment::Writing(supervisor.spawn_blocking(write, &runtime))
    }

    fn store_image(
        &self,
        file: Option<String>,
        image: skyhook_media::Image,
    ) -> io::Result<skyhook_media::ImageRef> {
        self.runtime
            .block_on(self.store.store_image(file, image))
            .map_err(io::Error::other)
    }

    fn send(&self, event: OutputEvent) -> io::Result<()> {
        let event = match event {
            OutputEvent::Capture(event) => event,
            OutputEvent::Image { file, image } => return self.store_image(file, image).map(drop),
        };
        let mut captures = self.captures.lock().unwrap_or_else(PoisonError::into_inner);
        match event {
            CaptureEvent::Open { id, field, kind } => {
                let std::collections::hash_map::Entry::Vacant(entry) = captures.entry(id) else {
                    return Err(io::Error::other("duplicate capture"));
                };
                entry.insert(CollectedCapture::Writing(StoredCapture::reserve(
                    &self.output,
                    &field,
                    kind,
                )?));
            }
            CaptureEvent::Write { id, data } => writing(&mut captures, id)?.append(&data)?,
            CaptureEvent::Latest { id, tail } => writing(&mut captures, id)?.latest(tail),
            CaptureEvent::Discard { id } => {
                writing(&mut captures, id)?.discard()?;
                captures.remove(&id);
            }
            CaptureEvent::Finish { id } => {
                let completed = writing(&mut captures, id)?.finish()?;
                captures.insert(id, CollectedCapture::Finished(completed));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::output::{Saved, tests::fixture};
    use skyhook_tools::output::TextCaptureField;
    use std::{
        future::{Future, poll_fn},
        io::Write,
        task::Poll,
    };

    #[test]
    fn chunked_validation_agrees_with_utf8_at_every_split() {
        let text = "aé€😀z".repeat(3);
        for size in 1..=text.len() {
            for end in 0..=text.len() {
                let prefix = &text.as_bytes()[..end];
                for tail in [&b""[..], b"\xff", b"\x82\xac", b"\xed\xa0\x80"] {
                    let bytes = [prefix, tail].concat();
                    assert_eq!(
                        bytes
                            .chunks(size)
                            .try_fold(Text::default(), Text::append)
                            .is_some_and(|text| text.len == 0),
                        std::str::from_utf8(&bytes).is_ok(),
                        "{size} {end} {tail:?}"
                    );
                }
            }
        }
    }

    fn text(output: &Output, field: TextCaptureField) -> StoredCapture {
        StoredCapture::reserve(output, &field.pointer(), CaptureKind::Text).unwrap()
    }

    fn captures(
        output: &Output,
        terminal: bool,
    ) -> Vec<skyhook_display::job::output::CaptureDescriptor> {
        super::super::available_captures(&Saved::load(output).unwrap(), terminal)
    }

    /// Polls a write exactly once, then drops it mid-flight.
    async fn poll_once(writing: impl Future) {
        tokio::pin!(writing);
        poll_fn(|cx| {
            let _ = writing.as_mut().poll(cx);
            Poll::Ready(())
        })
        .await;
    }

    #[tokio::test]
    async fn host_output_preserves_abandonment_and_imports_selected_captures() {
        let (_root, manager, job) = fixture(None).await;
        let host = HostOutput::new(&manager, job).await;
        let context = host.context();
        let mut retained = context
            .pending_stream_capture(
                FieldPointer::result().property("partial"),
                CaptureKind::Text,
            )
            .await
            .unwrap()
            .open();
        retained.write_all(b"buffered tail").unwrap();
        let mut discarded = context
            .text_capture(TextCaptureField::Content)
            .await
            .unwrap()
            .open();
        discarded.write_all(b"unpublished text").unwrap();
        // A forced abort can drop the outer context before it reaches settlement.
        drop(context);
        drop(host);
        drop(retained);
        drop(discarded);
        // Abandoned writes land on the blocking pool, which only the session's drain awaits.
        let output = manager.test_output(job).await;
        crate::tests::bounded(async {
            while output.test_bytes("/result/partial").as_deref() != Some(b"buffered tail")
                || output.test_bytes("/result/content").is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let host = HostOutput::new(&manager, job).await;
        let context = host.context();
        assert!(
            context
                .text_capture(TextCaptureField::Stdout)
                .await
                .unwrap()
                .open_async()
                .finish_nonempty()
                .await
                .unwrap()
                .is_none()
        );

        let mut writer = context
            .pending_stream_capture(
                FieldPointer::result().property("matches"),
                CaptureKind::Json,
            )
            .await
            .unwrap()
            .open();
        writer.write_all(b"[1]").unwrap();
        let selected = writer.finish().unwrap();
        let image = crate::tests::png(b"source").await;
        let reference = context
            .store_image(Some("image.png".into()), image.clone())
            .await
            .unwrap();
        context.settle().await.unwrap();
        assert_eq!(
            manager
                .store()
                .read_blob(&reference.blob, image.bytes().len())
                .await
                .unwrap(),
            image.bytes()
        );
        let output = host
            .finish(
                ProducedOutput::new(serde_json::json!({"matches": []}))
                    .with_captures(vec![selected])
                    .with_images(vec![reference]),
            )
            .unwrap();
        assert_eq!(output.captures[0].field.as_str(), "/result/matches");
        assert_eq!(
            manager
                .test_output(job)
                .await
                .test_bytes("/result/matches")
                .unwrap(),
            b"[1]"
        );
    }

    /// A capture is complete only once its job is terminal and its result references it.
    #[tokio::test]
    async fn captures_complete_with_the_terminal_result_that_references_them() {
        let (_root, manager, job) = fixture(None).await;
        let output = manager.test_output(job).await;
        let matches = "/result/matches".parse().unwrap();
        let mut capture = StoredCapture::reserve(&output, &matches, CaptureKind::Json).unwrap();
        capture.append(b"[\"a\"]").unwrap();
        let completed = capture.finish().unwrap();
        let empty = text(&output, TextCaptureField::Content).finish().unwrap();
        let descriptors = captures(&output, false);
        assert_eq!(descriptors.len(), 2);
        assert!(descriptors.iter().all(|capture| !capture.complete));
        let completed =
            ToolOutput::new(serde_json::json!({})).with_captures(vec![completed, empty]);
        manager.test_complete(job, completed).await;
        assert!(
            captures(&output, true)
                .iter()
                .all(|capture| capture.complete)
        );
        assert!(
            captures(&output, false)
                .iter()
                .all(|capture| !capture.complete)
        );
    }

    #[test]
    fn writer_failures_and_interrupted_writes_preserve_capture_policy() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_root, manager, job) = fixture(None).await;
            let output = manager.test_output(job).await;
            let context = HostOutput::new(&manager, job).await.context();
            let open = async |field| context.text_capture(field).await.unwrap();
            let content = TextCaptureField::Content.pointer();
            let mut capture = open(TextCaptureField::Content).await.open();
            capture.write_text("before failure\n").unwrap();
            let collision = StoredCapture::reserve(&output, &content, CaptureKind::Text);
            assert!(collision.is_err());
            assert_eq!(
                output.test_bytes(content.as_str()).unwrap(),
                b"before failure\n",
                "collision must not truncate or delete a live writer"
            );
            drop(capture);
            context.settle().await.unwrap();
            assert!(output.test_bytes(content.as_str()).is_none());

            let mut capture = open(TextCaptureField::Content).await.open();
            // Deterministic storage fault: the capture row disappears under the writer.
            let capture_id = Saved::load(&output).unwrap().captures[&content].id;
            output.db.delete_capture(capture_id).unwrap();
            assert!(capture.write_text("cannot write").is_err());
            assert!(capture.finish().is_err(), "an IO error poisons completion");
            assert!(output.test_bytes(content.as_str()).is_none());
            let mut capture = open(TextCaptureField::Stdout).await.open_async();
            // Several chunks, with characters across their boundaries.
            let payload = "é🦀".repeat(skyhook_worker::op::CHUNK_BYTES * 4 / 6);
            poll_once(capture.write_text(&payload)).await;
            assert!(capture.finish_nonempty().await.unwrap().is_some());
            let stdout = output
                .test_bytes(TextCaptureField::Stdout.pointer().as_str())
                .unwrap();
            assert_eq!(stdout, payload.as_bytes());
        });
    }
}
