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
use skyhook_base::job::JobId;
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
    pub(in crate::job::output) kind: CaptureKind,
    /// The file on the job's target that holds all of what this holds the first of.
    pub(in crate::job::output) file: Option<skyhook_worker::op::SpilledStream>,
}

fn database(error: crate::db::DbError) -> io::Error {
    io::Error::other(error)
}

pub(crate) struct StoredCapture {
    output: Output,
    completed: CompletedCapture,
    extent: CaptureExtent,
    /// The file that holds it, once it passed the saved-field limit.
    spilled: Option<std::fs::File>,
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
            completed: CompletedCapture {
                capture,
                field: field.clone(),
                kind,
                file: None,
            },
            extent: CaptureExtent::default(),
            spilled: None,
        })
    }

    /// Move the capture's rows to a new file in the session host's spill directory.
    fn spill(&mut self) -> io::Result<()> {
        let (capture, extent) = (self.completed.capture, self.extent);
        let (mut file, path) = self.output.spill_file(capture)?;
        let moved = (self.output.db).spill_capture(capture, extent, (&mut file, &path));
        if let Err(error) = moved {
            let _ = std::fs::remove_file(path.as_str());
            return Err(error);
        }
        self.spilled = Some(file);
        Ok(())
    }

    fn changed(&self) {
        self.output.changes.changed(self.output.run());
    }

    /// The latest of the stream the capture holds the first bytes of, as its target
    /// told it: kept in memory, where each replaces the one before.
    fn latest(&mut self, extent: CaptureExtent, text: String) {
        let latest = crate::session::LiveTail {
            extent,
            text: text.into(),
        };
        (self.output.changes).latest(self.completed.capture, Some(latest));
        self.changed();
    }

    pub(crate) fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.spilled.is_none()
            && self.extent.bytes + bytes.len() as u64 > self.output.spill.bytes
        {
            self.spill()?;
        }
        let (db, capture) = (&self.output.db, self.completed.capture);
        self.extent = match &mut self.spilled {
            Some(file) => {
                let after = self.extent.after(bytes);
                io::Write::write_all(file, bytes).map_err(SpillError::At)?;
                db.extend_spill(capture, after).map_err(database)?;
                after
            }
            None => (db.append_capture(capture, self.extent, bytes)).map_err(database)?,
        };
        self.changed();
        Ok(())
    }

    pub(crate) fn finish(&mut self) -> io::Result<CompletedCapture> {
        if let Some(file) = &self.spilled {
            file.sync_data().map_err(SpillError::At)?;
        }
        Ok(self.completed.clone())
    }

    /// A discarded capture takes the file it was moved to with it.
    fn discard(&mut self) -> io::Result<()> {
        let spilled = self.output.db.delete_capture(self.completed.capture);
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
        self.output.changes.latest(self.completed.capture, None);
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
            .block_on(self.store.store_image(file, &image))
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
            CaptureEvent::Latest { id, extent, text } => {
                writing(&mut captures, id)?.latest(extent, text)
            }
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
            .store_image(Some("image.png".into()), &image)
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
